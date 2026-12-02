//! Ingestion layer of the pipeline: defines upstream data sources and the
//! normalized update types they emit.
//!
//! # Components
//!
//! - [`Datasource`] — async producer that streams `(Update, DatasourceId)` into
//!   the pipeline.
//! - [`DatasourceId`] — identity used for routing and filtering.
//! - [`Update`] — unified payload consumed by downstream pipeline stages.
//! - [`UpdateType`] — declared set of update variants a datasource may emit.
//!
//! # Flow
//!
//! Each datasource runs in a dedicated Tokio task spawned by `Pipeline::run`.
//! It emits `(Update, DatasourceId)` pairs through an MPSC channel and
//! terminates when the `CancellationToken` is triggered or the channel is
//! closed.

use {
    crate::error::CarbonResult,
    async_trait::async_trait,
    chrono::{DateTime, Utc},
    solana_account::Account,
    solana_clock::Slot,
    solana_hash::Hash,
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    solana_transaction::versioned::VersionedTransaction,
    solana_transaction_status::{Rewards, TransactionStatusMeta},
    std::sync::Arc,
    tokio_util::sync::CancellationToken,
};

/// Metadata describing a datasource disconnection event.
///
/// Used for observability and gap detection in streaming sources. To backfill
/// what was missed, re-fetch every produced block in the closed range
/// `[last_slot_before_disconnect, first_slot_after_reconnect]` (e.g. via
/// `getBlocks`, which already excludes leader-skipped slots).
#[derive(Debug, Clone)]
pub struct DatasourceDisconnection {
    pub source: String,
    pub disconnect_time: DateTime<Utc>,
    pub last_slot_before_disconnect: Slot,
    pub first_slot_after_reconnect: Slot,
    /// Height delta between `last_slot_before_disconnect` and
    /// `first_slot_after_reconnect` (`first_slot_after_reconnect -
    /// last_slot_before_disconnect`).
    ///
    /// This is not a count of missed slots: it includes any leader-skipped
    /// heights in between, which never produced a block, and it is one
    /// short of the size of the inclusive backfill range `[last, first]`.
    /// Use this field only as a rough gap size; for backfilling, re-fetch
    /// the closed range `[last_slot_before_disconnect,
    /// first_slot_after_reconnect]` instead.
    pub missed_slots: u64,
}

/// Async producer trait implemented by all upstream data sources.
///
/// Runs as a dedicated task and streams `(Update, DatasourceId)` into the
/// pipeline. Implementations must respect the provided `CancellationToken` and
/// exit on shutdown. `update_types` declares which `Update` variants may be
/// emitted; it is informational, and the pipeline doesn't check it.
#[async_trait]
pub trait Datasource: Send + Sync {
    async fn consume(
        &self,
        id: DatasourceId,
        sender: tokio::sync::mpsc::Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()>;

    fn update_types(&self) -> Vec<UpdateType>;
}

/// Unique identifier for a datasource instance.
///
/// Used for filtering and routing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DatasourceId(Arc<str>);

impl DatasourceId {
    pub fn new_unique() -> Self {
        Self(uuid::Uuid::new_v4().to_string().into())
    }

    pub fn new_named(name: &str) -> Self {
        Self(name.into())
    }
}

/// Unified payload emitted by datasources into the pipeline.
#[derive(Debug, Clone)]
pub enum Update {
    Account(AccountUpdate),
    Transaction(Box<TransactionUpdate>),
    AccountDeletion(AccountDeletion),
    BlockDetails(BlockDetails),
    SlotStatus(SlotStatusUpdate),
}

/// Declared set of update variants a datasource may emit.
///
/// Informational: the pipeline doesn't check emitted updates against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateType {
    AccountUpdate,
    Transaction,
    AccountDeletion,
    BlockDetails,
    SlotStatus,
}

impl Update {
    pub fn update_type(&self) -> UpdateType {
        match self {
            Update::Account(_) => UpdateType::AccountUpdate,
            Update::Transaction(_) => UpdateType::Transaction,
            Update::AccountDeletion(_) => UpdateType::AccountDeletion,
            Update::BlockDetails(_) => UpdateType::BlockDetails,
            Update::SlotStatus(_) => UpdateType::SlotStatus,
        }
    }
}

/// Account state update emitted by streaming or snapshot sources.
#[derive(Debug, Clone)]
pub struct AccountUpdate {
    pub pubkey: Pubkey,
    pub account: Account,
    pub slot: u64,
    pub transaction_signature: Option<Signature>,
    pub bank_id: Option<u64>,
}

impl AccountUpdate {
    /// Converts zero-lamport account updates into deletion events.
    pub fn into_update(self) -> Update {
        let Self {
            pubkey,
            account,
            slot,
            transaction_signature,
            bank_id,
        } = self;

        if account.lamports == 0 {
            Update::AccountDeletion(AccountDeletion {
                pubkey,
                account,
                slot,
                transaction_signature,
                bank_id,
            })
        } else {
            Update::Account(Self {
                pubkey,
                account,
                slot,
                transaction_signature,
                bank_id,
            })
        }
    }
}

/// Full transaction payload with execution metadata.
#[derive(Debug, Clone)]
pub struct TransactionUpdate {
    pub signature: Signature,
    pub transaction: VersionedTransaction,
    pub meta: TransactionStatusMeta,
    pub is_vote: bool,
    pub slot: u64,
    pub index: Option<u64>,
    pub block_time: Option<i64>,
    pub block_hash: Option<Hash>,
    pub bank_id: Option<u64>,
}

/// Account closure event with the source's final account state.
#[derive(Debug, Clone)]
pub struct AccountDeletion {
    pub pubkey: Pubkey,
    pub account: Account,
    pub slot: u64,
    pub transaction_signature: Option<Signature>,
    pub bank_id: Option<u64>,
}

/// Block-level metadata emitted by block-aware datasources.
#[derive(Debug, Clone)]
pub struct BlockDetails {
    pub slot: u64,
    pub block_hash: Option<Hash>,
    pub previous_block_hash: Option<Hash>,
    pub rewards: Option<Rewards>,
    pub num_reward_partitions: Option<u64>,
    pub block_time: Option<i64>,
    pub block_height: Option<u64>,
    pub bank_id: Option<u64>,
    pub executed_transaction_count: Option<u64>,
    pub entries_count: Option<u64>,
}

/// Lifecycle status of a bank within a slot.
///
/// Only `Confirmed` and `Finalized` identify a winner: at most one bank per
/// slot reaches either, and `Processed` carries no precedence over its peers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotStatus {
    CreatedBank,
    Processed,
    Confirmed,
    Finalized,
    Dead(String),
    FirstShredReceived,
    Completed,
}

/// Slot lifecycle transition, used to resolve competing banks.
///
/// `bank_id` is `None` for `FirstShredReceived` and `Completed`, which are not
/// bank-scoped, and for `Dead` from validators before Agave 4.5, which do not
/// say which bank died. Servers predating the field send no bank id at all.
#[derive(Debug, Clone)]
pub struct SlotStatusUpdate {
    pub slot: u64,
    pub bank_id: Option<u64>,
    pub status: SlotStatus,
    pub parent: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_zero_lamport_updates_to_deletions() {
        let pubkey = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let transaction_signature = Some(Signature::new_unique());
        let account = Account {
            lamports: 0,
            data: vec![1, 2, 3],
            owner,
            executable: false,
            rent_epoch: 42,
        };

        let update = AccountUpdate {
            pubkey,
            account,
            slot: 7,
            transaction_signature,
            bank_id: None,
        }
        .into_update();

        let Update::AccountDeletion(deletion) = update else {
            panic!("expected account deletion");
        };
        assert_eq!(deletion.pubkey, pubkey);
        assert_eq!(deletion.account.owner, owner);
        assert_eq!(deletion.account.data, vec![1, 2, 3]);
        assert_eq!(deletion.slot, 7);
        assert_eq!(deletion.transaction_signature, transaction_signature);
    }

    #[test]
    fn keeps_funded_account_updates() {
        let update = AccountUpdate {
            pubkey: Pubkey::new_unique(),
            account: Account {
                lamports: 1,
                ..Account::default()
            },
            slot: 7,
            transaction_signature: None,
            bank_id: None,
        }
        .into_update();

        assert!(matches!(update, Update::Account(_)));
    }
}
