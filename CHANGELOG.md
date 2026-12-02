# Changelog

## [3.0.0] - 2026-12-02

Carbon 3.0 moves to Agave 4.4 and the Alpenglow block model, and ships the fixes made since 2.0 that change Carbon's API or behaviour. Most of them are in instruction and log extraction, pipeline shutdown and error handling, datasource backpressure and reconnects, and the generated decoders. It does not include the datasource and pipeline redesign mentioned in the 2.0 notes.

### Highlights

- Upgraded the workspace to Agave 4.4.2 and Rust 1.98.1.
- Added Alpenglow support:
    - `bank_id` on updates and metadata, to tell apart banks that compete for the same slot.
    - `Update::SlotStatus`, with pipes (`slot_status`, `slot_status_with_filters`), a `filter_slot_status` filter hook and the `carbon_slot_status_updates_processed_total` counter.
    - Opt-in slot status (`with_slot_status()`) and block meta (`with_block_meta()`) on Yellowstone and LaserStream. Block meta is delivered as `BlockDetails` with `executed_transaction_count` and `entries_count`.
- Published `carbon-jetstreamer-datasource` again, on the Solana v4 stack, and added `carbon-loader-v3-program-decoder`.
- Regenerated the decoders from their latest IDLs with Codama 1.11, and fixed the Token-2022 extension instructions and the system and stake decoders.
- Made the pipeline more robust:
    - A failing processor no longer keeps the update from the other pipes.
    - Shutting down with `ShutdownStrategy::ProcessPending`, the default, now drains pending updates.
    - Ctrl-C isn't lost while a processor is busy.
    - `Pipeline::run` returns datasource failures.
    - Datasources are stopped when `run()` ends early or the update channel closes, and metrics are exported on every stop.
- Datasources slow down when the pipeline falls behind instead of dropping updates. Yellowstone and LaserStream back off after stream errors and ping idle connections, and LaserStream gives up after repeated refusals and fails the pipeline. Yellowstone now logs a `DatasourceDisconnection` it can't deliver.
- Fixed transaction and instruction extraction:
    - CPIs up to depth 9 are delivered without panicking.
    - Instructions with unresolvable accounts are skipped instead of mislabelled.
    - Inner instructions recorded without stack heights (before about slot 219.9 million) are delivered.
    - Token balances without an owner and rewards of unknown types are kept.
    - RPC return data is base64-decoded.
    - Log events are paired with instructions by program and read only from `Program data:` lines.
- Postgres instruction rows are keyed by absolute path, so sibling CPIs at the same depth no longer overwrite each other. Account upserts ignore updates from an older slot.
- The validator snapshot datasource no longer depends on `solana-ledger`, so neither it nor the workspace needs Anza's RocksDB fork, a `[patch]` or libclang. It writes only its own `carbon-snapshot` folder.
- Cut the payload copies on the pipeline's hot paths.
- Updated `@sevenlabs-hq/carbon-cli`, `@sevenlabs-hq/carbon-codama-renderer` and `@sevenlabs-hq/carbon-versions` to 3.0.0, so their generated projects depend on Carbon 3, Agave 4.4.2 and Rust 1.98.1. Fixed several CLI scaffolding and IDL-reading issues along the way.

### Migration from Carbon 2

#### Toolchain and dependencies

Carbon 3 requires Rust 1.98.1. The companion 3.0.0 CLI, renderer and version-registry packages still require Node.js 20.18.0 or newer. Update every directly declared Carbon crate to `3.0.0`, and don't mix Carbon 3 with Carbon 2 datasource or decoder crates in one dependency graph.

Carbon's API exposes Solana SDK types. Projects that declare these crates themselves need the majors Agave 4.4.2 uses: `solana-account` 5, `solana-clock` 4, `solana-instruction` 4, `solana-message` 5, `solana-transaction` 5 and `solana-transaction-error` 4. Agave crates pinned directly should be `=4.4.2`.

#### Removed APIs

- `carbon-helius-atlas-ws-datasource` is removed and has no 3.0 release.
- `YellowstoneGrpcClientConfig::with_reconnect` and its `reconnect` field are removed. Since `yellowstone-grpc-client` 14 the client ignores that setting. The datasource's own reconnect loop is unchanged.
- `carbon_core::transformers::extract_account_metas` is removed. `extract_instructions_with_metadata(&transaction_metadata, &transaction_update)` returns every instruction of a transaction with its accounts resolved, lookup tables included.
- The `CarbonDeserialize` trait is removed, and `decode_log_events::<T>()` becomes `decode_log_events(T::decode)`. Pass any `fn(&[u8]) -> Option<T>`.
- These error variants, which Carbon never returned, are removed. Delete any match arm that names one:
    - `Error::MissingUpdateTypeInDatasource`
    - `Error::FailedToReceiveUpdates`
    - `Error::MissingInnerInstructions`
    - `Error::MissingInstructionData`
    - `Error::MissingAccountInTransaction`
    - `ConversionError::InvalidEnum`

#### New fields and variants

- `AccountUpdate`, `TransactionUpdate`, `AccountDeletion`, `BlockDetails`, `TransactionMetadata` and `AccountMetadata` have a `bank_id: Option<u64>` field. Custom datasources that build them need to set it, to `None` when the source has no bank id.
- `BlockDetails` also has `executed_transaction_count` and `entries_count`.
- `Update` and `UpdateType` have a `SlotStatus` variant, so an exhaustive `match` needs an arm for it.

#### Pipe traits

`AccountPipes::run`, `AccountDeletionPipes::run`, `BlockDetailsPipes::run` and `SlotStatusPipes::run` take their payload by reference. Account pipes get `(&AccountMetadata, &solana_account::Account)` instead of a tuple. This affects only code that implements these traits or calls `run` itself; pipelines built with `PipelineBuilder` and a `Processor` need no changes.

#### Instruction decoder collections

- `InstructionDecoderCollection` no longer requires `Eq + Hash`, and the enums `instruction_decoder_collection!` generates no longer derive them. Code that hashes or compares those enums, or relies on the implied bounds, needs updating.
- Generated decoders work in a collection and in transaction pipes only with their `serde` feature on. A decoder generated with no `serde` feature at all needs to be regenerated with one.
- A program ID in a collection that doesn't name a constant is now a compile error, including a catch-all in the last 4-part entry such as `Any => _any => …`. Make that a 3-part entry; 3-part entries are tried when no 4-part entry matches.

#### Generated decoders

- Fields with unusual layouts use new types: `U64PrefixString`, `U64PrefixBytes`, `U8PrefixBytes`, `RemainderVec<T>` and `ZeroableOptionPubkey`. They deref to the inner value and convert both ways with `From`, so reads keep working, but moves, pattern matches and explicit type annotations need `.0` or `.into()`. Affected: system and stake program seeds, loader-v3 `Write`, Token and Token-2022 instruction arguments, and Token `batch`. Postgres columns and GraphQL fields keep their plain types.
- Stake instruction account structs gain optional sysvar accounts, set to `None` when the client left them out.
- Decoders whose IDLs gained instructions or accounts have new enum variants.
- 34 Token-2022 extension instructions, and stake accounts, nonce accounts and `Reallocate`, now decode to their real values. Data stored from earlier decoders has wrong values for them.

#### Behaviour changes to check

- `SlotRangeFilter` is half-open, `[from, to)`, as documented. An update at slot `to` is excluded unless it carries a transaction index below the bound's. With versioned decoders, the old and new versions no longer both process the boundary slot.
- Yellowstone, LaserStream, RPC block subscribe, RPC program subscribe and the RPC transaction crawler wait for the pipeline instead of dropping updates when it falls behind. `ConnectionConfig::default()` for the transaction crawler now sets `blocking_send: true`.
- `Pipeline::run` returns an error when a datasource fails. LaserStream ends `consume` with `FailedToConsumeDatasource` after 10 refused or short sessions in a row, where it used to retry forever.
- Converting a transaction meta that contains a parsed inner instruction is now an error. Fetch metas with `base64` or `json` encoding.
- `PipelineBuilder::build()` rejects a `channel_buffer_size` of 0 or above `tokio::sync::Semaphore::MAX_PERMITS`.
- Postgres:
    - Instruction tables are re-keyed by `(__signature, __absolute_path)`. The migration runs on its own wherever the existing instruction migrations are registered: generic tables through `GenericInstructionMigration`, and each generated decoder through its instructions migration. Rows written before it keep the part of their path that is known.
    - Instruction row `Key` types become `(String, Vec<i16>)`.
    - An account update from a slot older than the stored row is dropped, so truncate the tables before reusing a database after a chain reset.
- Validator snapshot datasource:
    - The only thing it writes into the ledger directory is a `carbon-snapshot` folder, which it removes at the end. A folder with that name that is already there is deleted.
    - It always reads the genesis from `genesis.tar.bz2`.
    - A failed load names the snapshot archive in its error.
- Jetstreamer: `JetstreamerRange::Slot(start, end)` includes `end`, matching `Epoch`, so ranges built with an exclusive end stream one extra slot.

### Carbon 3 datasource set

The Carbon 3 publication contains these twelve datasource crates:

- Helius GPA V2, GTFA and LaserStream
- Jetstreamer
- RPC block crawler, block subscribe, GPA, program subscribe and transaction crawler
- Stream message
- Validator snapshot
- Yellowstone gRPC

`carbon-jetstreamer-datasource` is published for the first time since 1.0. It vendors Jetstreamer's firehose library from [vaultic-win/jetstreamer](https://github.com/vaultic-win/jetstreamer) at `59d4ced`, which parses Transaction V1 and decodes the `VATDebit` rewards that every epoch-boundary block has carried since Alpenglow. It does this because no `jetstreamer-firehose` release builds on the Solana v4 stack yet.

`carbon-helius-atlas-ws-datasource` is removed. `carbon-jito-shredstream-grpc-datasource` is still not published: it doesn't support Transaction V1 yet and stays on the Solana v3 stack. Earlier versions of both remain available, but they must not be selected as Carbon 3 dependencies.

## [2.0.0] - 2026-09-04

Carbon 2.0 is the Agave 4 compatibility release. It upgrades the supported Solana dependency cohort, adds end-to-end Transaction V1 handling, and standardizes account-closure delivery without introducing the larger datasource and pipeline redesign planned for Carbon 3.

### Highlights

- Upgraded the workspace to the Agave 4.2-compatible Solana crates and Rust 1.96.1.
- Added Transaction V1 conversion and instruction traversal, including runtime inner instructions and V1 account metadata.
- Added strict Yellowstone protobuf conversion for legacy, V0, and V1 transactions.
- Classified zero-lamport account updates as `Update::AccountDeletion` consistently while preserving the final `Account` state.
- Added an optional starting slot to Helius LaserStream and opt-in tonic client reconnection to Yellowstone.
- Added native Codama event rendering, event-CPI discriminator exports, encoded discriminator handling, and base58 instruction-metadata serialization.
- Hardened instruction handling for short log events and invalid CPI stack heights, and sanitized exported Prometheus metric names.
- Updated the projects generated by `@sevenlabs-hq/carbon-cli` and `@sevenlabs-hq/carbon-codama-renderer` 2.0.0 to depend on Carbon 2 crates.
- Corrected the CLI package's ESM and CommonJS export paths.
- Made the CLI reject GraphQL scaffolds without the Postgres storage layer they require.
- Fixed template lookup through the renderer's CommonJS entry point.
- Raised the npm packages' runtime requirement to Node.js 20.18.0.

### Migration from Carbon 1

#### Toolchain and dependencies

Carbon 2 requires Rust 1.96.1. The companion 2.0.0 CLI, renderer, and version-registry packages require Node.js 20.18.0 or newer. Update every directly declared Carbon crate to `2.0.0` and keep direct Solana dependencies compatible with the Agave 4.2 cohort. Do not mix Carbon 2 with Carbon 1 datasource or decoder crates in one dependency graph.

If Carbon types appear in your public API, update imports and fix type mismatches after resolving the new Solana crates. A single version of each Solana type crate should resolve in the final graph.

#### Transaction source configuration

Caller-owned RPC block configurations must opt into Transaction V1 and request a binary transaction encoding. Carbon cannot reconstruct the original transaction from `Json` or `JsonParsed` payloads.

```rust
RpcBlockSubscribeConfig {
    encoding: Some(UiTransactionEncoding::Base64),
    transaction_details: Some(TransactionDetails::Full),
    max_supported_transaction_version: Some(1),
    ..RpcBlockSubscribeConfig::default()
}
```

Use the equivalent fields on `RpcBlockConfig` when constructing `RpcBlockCrawler`. Carbon's RPC transaction crawler and Helius GTFA datasource set V1 and Base64 internally.

For Helius Atlas transaction subscriptions, override the SDK's JSON-parsed default and keep V1 enabled:

```rust
TransactionSubscribeOptions {
    encoding: Some(UiEnhancedTransactionEncoding::Base64),
    max_supported_transaction_version: Some(1),
    ..TransactionSubscribeOptions::default()
}
```

#### Account deletions

`AccountDeletion` now contains the source's final `account: Account`. Custom datasources should construct an `AccountUpdate` and call `into_update()` so every zero-lamport account is normalized at the same boundary.

The former `account_deletions_tracked` constructor argument and fields were removed. Remove that argument when constructing:

- `HeliusWebsocket`
- `LaserStreamGeyserClient`
- `YellowstoneGrpcGeyserClient`
- `StreamMessageClient`

If you construct `AccountDeletion` directly, provide its new `account` field.

#### Datasource configuration changes

- `LaserStreamClientConfig::new` has a new trailing `from_slot: Option<u64>` argument. Pass `None` to preserve the previous starting behavior, or use `LaserStreamClientConfig::default()` and set the field.
- Yellowstone tonic client reconnection is disabled by default. Opt in with `YellowstoneGrpcClientConfig::with_reconnect(ReconnectConfig)` when the upstream supports replay appropriate for your pipeline.

#### SPL Token account helpers

The `Mint::decode`, `Multisig::decode`, and `Token::decode` convenience methods in `carbon-token-program-decoder` were removed. Direct callers should unpack with `solana_program_pack::Pack` and convert the result:

```rust
let token = spl_token_interface::state::Account::unpack(data)
    .ok()
    .map(carbon_token_program_decoder::accounts::token::Token::from);
```

Normal decoding through `TokenProgramDecoder` requires no special migration.

### Carbon 2 datasource set

The Carbon 2 publication contains these twelve datasource crates:

- Helius Atlas WS, GPA V2, GTFA, and LaserStream
- RPC block crawler, block subscribe, GPA, program subscribe, and transaction crawler
- Stream message
- Validator snapshot
- Yellowstone gRPC

`carbon-jito-shredstream-grpc-datasource` and `carbon-jetstreamer-datasource` are not published on the 2.0 line. Jito Shredstream does not yet support Transaction V1, while Jetstreamer does not yet support the Solana v4 stack. Existing versions remain available, but they must not be selected as Carbon 2 dependencies.
