//! Writes a full snapshot archive with Agave's own code, then checks the datasource loads it and
//! delivers the accounts its filters select.

use {
    agave_snapshots::snapshot_config::SnapshotConfig,
    carbon_core::datasource::{Datasource, DatasourceId, Update},
    carbon_validator_snapshot_datasource::{SnapshotDatasource, SnapshotSource},
    solana_account::{Account, AccountSharedData},
    solana_hash::Hash,
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::Bank, genesis_utils::create_genesis_config_with_leader, snapshot_bank_utils,
    },
    std::{fs::File, path::Path},
    tokio_util::sync::CancellationToken,
};

/// Archives `genesis.bin` as `genesis.tar.bz2`, the layout a validator's ledger directory uses.
fn write_genesis_archive(genesis_bin: &Path, ledger_directory: &Path) {
    let archive = File::create(ledger_directory.join("genesis.tar.bz2")).unwrap();
    let mut builder = tar::Builder::new(bzip2::write::BzEncoder::new(
        archive,
        bzip2::Compression::default(),
    ));
    builder
        .append_path_with_name(genesis_bin, "genesis.bin")
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn loads_accounts_from_a_full_snapshot_archive() {
    let validator = Pubkey::new_unique();
    let mut genesis_config =
        create_genesis_config_with_leader(1_000_000_000_000, &validator, 1_000_000_000)
            .genesis_config;

    let program = Pubkey::new_unique();
    let owned_by_program = Pubkey::new_unique();
    let listed = Pubkey::new_unique();
    let unrelated = Pubkey::new_unique();
    let account = |data: Vec<u8>, owner: Pubkey| {
        AccountSharedData::from(Account {
            lamports: 10_000_000,
            data,
            owner,
            executable: false,
            rent_epoch: u64::MAX,
        })
    };
    // Genesis accounts count toward the bank's capitalization, which loading verifies.
    genesis_config.add_account(owned_by_program, account(vec![1, 2, 3], program));
    genesis_config.add_account(listed, account(vec![4, 5], Pubkey::new_unique()));
    genesis_config.add_account(unrelated, account(vec![6], Pubkey::new_unique()));

    // The datasource rejects a bank at slot 0, so the snapshot is taken at slot 1.
    let (genesis_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
    genesis_bank.fill_bank_with_ticks_for_tests();
    let bank = Bank::new_from_parent_with_bank_forks(
        &bank_forks,
        genesis_bank.clone(),
        *genesis_bank.leader(),
        1,
    );
    bank.fill_bank_with_ticks_for_tests();
    bank.set_block_id(Some(Hash::default()));

    let ledger_directory = tempfile::tempdir().unwrap();
    let snapshots_directory = ledger_directory.path().join("snapshots");
    std::fs::create_dir(&snapshots_directory).unwrap();
    let bank_snapshots_directory = tempfile::tempdir().unwrap();
    let snapshot_config = SnapshotConfig {
        full_snapshot_archives_dir: snapshots_directory.clone(),
        incremental_snapshot_archives_dir: snapshots_directory,
        bank_snapshots_dir: bank_snapshots_directory.path().to_path_buf(),
        // Registered io_uring buffers need more locked memory than CI runners allow.
        use_registered_io_uring_buffers: false,
        ..SnapshotConfig::default()
    };
    snapshot_bank_utils::bank_to_full_snapshot_archive(&snapshot_config, &bank).unwrap();

    let genesis_directory = tempfile::tempdir().unwrap();
    genesis_config.write(genesis_directory.path()).unwrap();
    write_genesis_archive(
        &genesis_directory.path().join("genesis.bin"),
        ledger_directory.path(),
    );

    let datasource = SnapshotDatasource::new(
        SnapshotSource::LocalPath(ledger_directory.path().to_path_buf()),
        vec![program],
        vec![listed],
    );
    let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
    datasource
        .consume(DatasourceId::new_unique(), sender, CancellationToken::new())
        .await
        .unwrap();

    let mut updates = Vec::new();
    while let Ok((update, _)) = receiver.try_recv() {
        let Update::Account(update) = update else {
            panic!("expected only account updates, got {update:?}");
        };
        updates.push(update);
    }
    updates.sort_by_key(|update| update.account.data.clone());

    assert_eq!(updates.len(), 2, "{updates:?}");
    assert_eq!(updates[0].pubkey, owned_by_program);
    assert_eq!(updates[0].account.owner, program);
    assert_eq!(updates[0].account.data, vec![1, 2, 3]);
    assert_eq!(updates[1].pubkey, listed);
    assert_eq!(updates[1].account.data, vec![4, 5]);
    assert!(updates.iter().all(|update| update.slot == 1));
    assert!(
        !ledger_directory.path().join("carbon-snapshot").exists(),
        "the work directory outlived the scan"
    );
}
