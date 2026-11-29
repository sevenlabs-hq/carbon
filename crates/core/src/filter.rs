//! Per-pipe filtering layer applied to updates before processing.
//!
//! # Components
//!
//! - [`Filter`] — trait with per-`Update` hooks. Defaults to `Accept`;
//!   implementations override only relevant variants.
//! - [`FilterContext`] — read-only context passed to each hook (includes the
//!   originating [`DatasourceId`]).
//! - [`FilterResult`] — `Accept` / `Reject` decision returned by hooks.
//!
//! # Built-in implementations
//!
//! - [`DatasourceFilter`] — restricts processing to a fixed set of
//!   [`DatasourceId`]s.
//! - [`SlotRangeFilter`] — filters updates within a half-open `[from, to)`
//!   slot/transaction-index range.
//! - [`DeduplicationFilter`] — drops duplicate `(signature, path)` or
//!   `(signature, pubkey)` entries within a TTL window.

use {
    crate::{
        account::AccountMetadata,
        datasource::{AccountDeletion, BlockDetails, DatasourceId, SlotStatusUpdate},
        instruction::{NestedInstruction, NestedInstructions},
        transaction::TransactionMetadata,
    },
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, RwLock,
        },
        time::{Duration, Instant},
    },
};

/// Read-only context passed to each `Filter` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterContext<'a> {
    pub datasource_id: &'a DatasourceId,
}

/// Decision returned by a `Filter` hook.
///
/// `Reject` skips the update for the current pipe only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterResult {
    Accept,
    Reject,
}

/// Pipe-level gate evaluated for every incoming update.
///
/// Each hook returns `Accept` (forward) or `Reject` (skip). All hooks
/// default to `Accept`.
pub trait Filter: Send + Sync {
    fn filter_account(
        &self,
        _context: &FilterContext,
        _account_metadata: &AccountMetadata,
        _account: &solana_account::Account,
    ) -> FilterResult {
        FilterResult::Accept
    }

    fn filter_instruction(
        &self,
        _context: &FilterContext,
        _nested_instruction: &NestedInstruction,
    ) -> FilterResult {
        FilterResult::Accept
    }

    fn filter_transaction(
        &self,
        _context: &FilterContext,
        _transaction_metadata: &TransactionMetadata,
        _nested_instructions: &NestedInstructions,
    ) -> FilterResult {
        FilterResult::Accept
    }

    fn filter_account_deletion(
        &self,
        _context: &FilterContext,
        _account_deletion: &AccountDeletion,
    ) -> FilterResult {
        FilterResult::Accept
    }

    fn filter_block_details(
        &self,
        _context: &FilterContext,
        _block_details: &BlockDetails,
    ) -> FilterResult {
        FilterResult::Accept
    }

    fn filter_slot_status(
        &self,
        _context: &FilterContext,
        _slot_status: &SlotStatusUpdate,
    ) -> FilterResult {
        FilterResult::Accept
    }
}

const DEDUP_CLEANUP_INTERVAL_SECS: u64 = 60;

type SeenInstructionsMap = HashMap<(Signature, Vec<u8>), Instant>;
type SeenAccountsMap = HashMap<(Signature, Pubkey), Instant>;

/// Drops duplicate instructions/accounts within a TTL window.
///
/// Keys instructions by `(signature, absolute_path)` and accounts by
/// `(signature, pubkey)`, so an account update without a transaction
/// signature always passes. Periodically purges expired entries to bound
/// memory.
///
/// Deliberately not keyed by `bank_id`: it is node-local, so two providers
/// report unrelated values and every cross-provider duplicate would pass
/// through. Competing banks are resolved via `Update::SlotStatus` instead.
pub struct DeduplicationFilter {
    seen_instructions: Arc<RwLock<SeenInstructionsMap>>,
    seen_accounts: Arc<RwLock<SeenAccountsMap>>,
    ttl: Duration,
    creation: Instant,
    last_cleanup_secs: AtomicU64,
}

impl DeduplicationFilter {
    pub fn new(ttl: Duration) -> Self {
        let creation = Instant::now();
        Self {
            seen_instructions: Arc::new(RwLock::new(HashMap::new())),
            seen_accounts: Arc::new(RwLock::new(HashMap::new())),
            ttl,
            creation,
            last_cleanup_secs: AtomicU64::new(0),
        }
    }

    pub fn cleanup_expired(&self) {
        let cutoff = Instant::now() - self.ttl;

        if let Ok(mut seen) = self.seen_instructions.write() {
            seen.retain(|_, t| *t > cutoff);
        }

        if let Ok(mut seen) = self.seen_accounts.write() {
            seen.retain(|_, t| *t > cutoff);
        }

        self.last_cleanup_secs
            .store(self.creation.elapsed().as_secs(), Ordering::Relaxed);
    }

    #[inline(always)]
    fn cleanup_if_needed(&self) {
        let elapsed_secs = self.creation.elapsed().as_secs();
        let last = self.last_cleanup_secs.load(Ordering::Relaxed);

        if elapsed_secs.saturating_sub(last) >= DEDUP_CLEANUP_INTERVAL_SECS {
            self.cleanup_expired();
        }
    }
}

impl Filter for DeduplicationFilter {
    #[inline(always)]
    fn filter_instruction(
        &self,
        _context: &FilterContext,
        nested_instruction: &NestedInstruction,
    ) -> FilterResult {
        self.cleanup_if_needed();

        let sig = nested_instruction.metadata.transaction_metadata.signature;
        let path = nested_instruction.metadata.absolute_path.clone();
        let key = (sig, path);

        let Ok(mut seen) = self.seen_instructions.write() else {
            return FilterResult::Accept;
        };

        if seen.insert(key, Instant::now()).is_none() {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    #[inline(always)]
    fn filter_account(
        &self,
        _context: &FilterContext,
        account_metadata: &AccountMetadata,
        _account: &solana_account::Account,
    ) -> FilterResult {
        self.cleanup_if_needed();

        let Some(tx_sig) = account_metadata.transaction_signature else {
            return FilterResult::Accept;
        };

        let key = (tx_sig, account_metadata.pubkey);

        let Ok(mut seen) = self.seen_accounts.write() else {
            return FilterResult::Accept;
        };

        if seen.insert(key, Instant::now()).is_none() {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }
}

/// Accepts only updates from a predefined set of [`DatasourceId`]s.
pub struct DatasourceFilter {
    pub allowed_datasources: Vec<DatasourceId>,
}

impl DatasourceFilter {
    pub fn new(datasource_id: DatasourceId) -> Self {
        Self {
            allowed_datasources: vec![datasource_id],
        }
    }

    pub fn new_many(datasource_ids: Vec<DatasourceId>) -> Self {
        Self {
            allowed_datasources: datasource_ids,
        }
    }

    fn allows(&self, datasource_id: &DatasourceId) -> bool {
        self.allowed_datasources.contains(datasource_id)
    }
}

impl Filter for DatasourceFilter {
    fn filter_account(
        &self,
        context: &FilterContext,
        _account_metadata: &AccountMetadata,
        _account: &solana_account::Account,
    ) -> FilterResult {
        if self.allows(context.datasource_id) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_instruction(
        &self,
        context: &FilterContext,
        _nested_instruction: &NestedInstruction,
    ) -> FilterResult {
        if self.allows(context.datasource_id) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_transaction(
        &self,
        context: &FilterContext,
        _transaction_metadata: &TransactionMetadata,
        _nested_instructions: &NestedInstructions,
    ) -> FilterResult {
        if self.allows(context.datasource_id) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_account_deletion(
        &self,
        context: &FilterContext,
        _account_deletion: &AccountDeletion,
    ) -> FilterResult {
        if self.allows(context.datasource_id) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_block_details(
        &self,
        context: &FilterContext,
        _block_details: &BlockDetails,
    ) -> FilterResult {
        if self.allows(context.datasource_id) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_slot_status(
        &self,
        context: &FilterContext,
        _slot_status: &SlotStatusUpdate,
    ) -> FilterResult {
        if self.allows(context.datasource_id) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }
}

/// Half-open `[from, to)` slot range filter with optional transaction-index
/// precision. An update without a transaction index counts as the last one in
/// its slot.
#[derive(Debug, Clone)]
pub struct SlotRangeFilter {
    from_slot: Option<u64>,
    from_transaction_index: Option<u64>,
    to_slot: Option<u64>,
    to_transaction_index: Option<u64>,
}

impl SlotRangeFilter {
    pub fn from(slot: u64, transaction_index: Option<u64>) -> Self {
        Self {
            from_slot: Some(slot),
            from_transaction_index: transaction_index,
            to_slot: None,
            to_transaction_index: None,
        }
    }

    pub fn to(slot: u64, transaction_index: Option<u64>) -> Self {
        Self {
            from_slot: None,
            from_transaction_index: None,
            to_slot: Some(slot),
            to_transaction_index: transaction_index,
        }
    }

    pub fn between(
        from_slot: u64,
        from_transaction_index: Option<u64>,
        to_slot: u64,
        to_transaction_index: Option<u64>,
    ) -> Self {
        Self {
            from_slot: Some(from_slot),
            from_transaction_index,
            to_slot: Some(to_slot),
            to_transaction_index,
        }
    }

    #[inline(always)]
    pub fn contains(&self, slot: u64, index: Option<u64>) -> bool {
        if let Some(from) = self.from_slot {
            if slot < from {
                return false;
            }

            if slot == from {
                if let (Some(from_idx), Some(tx_idx)) = (self.from_transaction_index, index) {
                    if tx_idx < from_idx {
                        return false;
                    }
                }
            }
        }

        if let Some(to) = self.to_slot {
            if slot > to {
                return false;
            }

            if slot == to {
                match (self.to_transaction_index, index) {
                    (Some(to_idx), Some(tx_idx)) if tx_idx < to_idx => {}
                    _ => return false,
                }
            }
        }

        true
    }
}

impl Filter for SlotRangeFilter {
    fn filter_instruction(
        &self,
        _context: &FilterContext,
        nested_instruction: &NestedInstruction,
    ) -> FilterResult {
        let slot = nested_instruction.metadata.transaction_metadata.slot;
        let index = nested_instruction.metadata.transaction_metadata.index;

        if self.contains(slot, index) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_account(
        &self,
        _context: &FilterContext,
        account_metadata: &AccountMetadata,
        _account: &solana_account::Account,
    ) -> FilterResult {
        if self.contains(account_metadata.slot, None) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_transaction(
        &self,
        _context: &FilterContext,
        transaction_metadata: &TransactionMetadata,
        _nested_instructions: &NestedInstructions,
    ) -> FilterResult {
        if self.contains(transaction_metadata.slot, transaction_metadata.index) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_account_deletion(
        &self,
        _context: &FilterContext,
        account_deletion: &AccountDeletion,
    ) -> FilterResult {
        if self.contains(account_deletion.slot, None) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_block_details(
        &self,
        _context: &FilterContext,
        block_details: &BlockDetails,
    ) -> FilterResult {
        if self.contains(block_details.slot, None) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }

    fn filter_slot_status(
        &self,
        _context: &FilterContext,
        slot_status: &SlotStatusUpdate,
    ) -> FilterResult {
        if self.contains(slot_status.slot, None) {
            FilterResult::Accept
        } else {
            FilterResult::Reject
        }
    }
}
