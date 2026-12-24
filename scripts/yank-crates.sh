#!/usr/bin/env bash

set -euo pipefail

VERSION="${VERSION:-3.0.0}"

workspace_crates=(
    carbon-macros
    carbon-proc-macros
    carbon-test-utils
    carbon-core

    carbon-log-metrics
    carbon-prometheus-metrics

    carbon-helius-gpa-v2-datasource
    carbon-helius-gtfa-datasource
    carbon-helius-laserstream-datasource
    carbon-jetstreamer-datasource
    carbon-rpc-block-crawler-datasource
    carbon-rpc-block-subscribe-datasource
    carbon-rpc-gpa-datasource
    carbon-rpc-program-subscribe-datasource
    carbon-rpc-transaction-crawler-datasource
    carbon-stream-message-datasource
    carbon-validator-snapshot-datasource
    carbon-yellowstone-grpc-datasource

    carbon-address-lookup-table-decoder
    carbon-associated-token-account-decoder
    carbon-bonkswap-decoder
    carbon-boop-decoder
    carbon-bubblegum-decoder
    carbon-circle-message-transmitter-v2-decoder
    carbon-circle-token-messenger-v2-decoder
    carbon-dflow-aggregator-v4-decoder
    carbon-drift-v2-decoder
    carbon-fluxbeam-decoder
    carbon-gavel-decoder
    carbon-heaven-decoder
    carbon-jupiter-dca-decoder
    carbon-jupiter-lend-decoder
    carbon-jupiter-limit-order-2-decoder
    carbon-jupiter-limit-order-decoder
    carbon-jupiter-perpetuals-decoder
    carbon-jupiter-swap-decoder
    carbon-kamino-farms-decoder
    carbon-kamino-lending-decoder
    carbon-kamino-limit-order-decoder
    carbon-kamino-vault-decoder
    carbon-lifinity-amm-v2-decoder
    carbon-loader-v3-program-decoder
    carbon-marginfi-v2-decoder
    carbon-marinade-finance-decoder
    carbon-memo-program-decoder
    carbon-meteora-damm-v2-decoder
    carbon-meteora-dbc-decoder
    carbon-meteora-dlmm-decoder
    carbon-meteora-pools-decoder
    carbon-meteora-vault-decoder
    carbon-moonshot-decoder
    carbon-mpl-core-decoder
    carbon-mpl-token-metadata-decoder
    carbon-name-service-decoder
    carbon-okx-dex-decoder
    carbon-onchain-labs-dex-v2-decoder
    carbon-openbook-v2-decoder
    carbon-orca-whirlpool-decoder
    carbon-pancake-swap-decoder
    carbon-phoenix-v1-decoder
    carbon-pump-fees-decoder
    carbon-pump-swap-decoder
    carbon-pumpfun-decoder
    carbon-raydium-amm-v4-decoder
    carbon-raydium-clmm-decoder
    carbon-raydium-cpmm-decoder
    carbon-raydium-launchpad-decoder
    carbon-raydium-liquidity-locking-decoder
    carbon-raydium-stable-swap-decoder
    carbon-sharky-decoder
    carbon-solayer-restaking-program-decoder
    carbon-stabble-stable-swap-decoder
    carbon-stabble-weighted-swap-decoder
    carbon-stake-program-decoder
    carbon-swig-decoder
    carbon-system-program-decoder
    carbon-token-2022-decoder
    carbon-token-program-decoder
    carbon-toro-protocol-decoder
    carbon-toro-protocol-live-decoder
    carbon-vertigo-decoder
    carbon-virtuals-decoder
    carbon-wavebreak-decoder
    carbon-zeta-decoder
)

for crate in "${workspace_crates[@]}"; do
    echo "--- Yanking $crate version $VERSION"
    cargo yank --version "$VERSION" "$crate"
done

echo "All crates yanked for version $VERSION"
