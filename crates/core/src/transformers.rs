//! Internal helpers that turn datasource payloads into pipeline-ready
//! shapes.
//!
//! # Components
//!
//! - [`extract_instructions_with_metadata`] — flattens the top-level
//!   instructions and inner-instructions of a `TransactionUpdate` into a single
//!   ordered list paired with `InstructionMetadata`.
//! - [`transaction_metadata_from_original_meta`] — converts the string-typed
//!   `UiTransactionStatusMeta` (RPC representation) into the binary
//!   `TransactionStatusMeta` that the pipeline expects.

#[cfg(feature = "yellowstone")]
pub mod yellowstone;

use {
    crate::{
        datasource::TransactionUpdate,
        error::{CarbonResult, Error},
        instruction::{
            lacks_stack_heights, stack_heights_from_logs, InstructionMetadata,
            MAX_INSTRUCTION_STACK_DEPTH,
        },
        transaction::TransactionMetadata,
    },
    solana_instruction::AccountMeta,
    solana_message::{
        compiled_instruction::CompiledInstruction, v0::LoadedAddresses, VersionedMessage,
    },
    solana_pubkey::Pubkey,
    solana_transaction_context::transaction::TransactionReturnData,
    solana_transaction_status::{
        InnerInstruction, InnerInstructions, Reward, TransactionStatusMeta,
        TransactionTokenBalance, UiInstruction, UiLoadedAddresses, UiTransactionStatusMeta,
    },
    std::{collections::HashSet, str::FromStr, sync::Arc},
};

pub fn extract_instructions_with_metadata(
    transaction_metadata: &Arc<TransactionMetadata>,
    transaction_update: &TransactionUpdate,
) -> CarbonResult<Vec<(InstructionMetadata, solana_instruction::Instruction)>> {
    Ok(extract_instructions_from_parts(
        transaction_metadata,
        &transaction_update.transaction.message,
        &transaction_update.meta,
    ))
}

pub(crate) fn extract_instructions_from_parts(
    transaction_metadata: &Arc<TransactionMetadata>,
    message: &VersionedMessage,
    meta: &TransactionStatusMeta,
) -> Vec<(InstructionMetadata, solana_instruction::Instruction)> {
    let mut instructions_with_metadata = Vec::with_capacity(32);

    match message {
        VersionedMessage::Legacy(legacy) => {
            process_instructions(
                &legacy.account_keys,
                message,
                meta,
                transaction_metadata,
                &mut instructions_with_metadata,
                |_, idx| {
                    legacy.is_maybe_writable_with_reserved_addresses(idx, None::<&HashSet<Pubkey>>)
                },
                |_, idx| legacy.is_signer(idx),
            );
        }
        VersionedMessage::V0(v0) => {
            let mut account_keys: Vec<Pubkey> = Vec::with_capacity(
                v0.account_keys.len()
                    + meta.loaded_addresses.writable.len()
                    + meta.loaded_addresses.readonly.len(),
            );

            account_keys.extend_from_slice(&v0.account_keys);
            account_keys.extend_from_slice(&meta.loaded_addresses.writable);
            account_keys.extend_from_slice(&meta.loaded_addresses.readonly);

            process_instructions(
                &account_keys,
                message,
                meta,
                transaction_metadata,
                &mut instructions_with_metadata,
                |key, idx| {
                    let num_static = v0.account_keys.len();
                    if idx < num_static {
                        let num_signers = v0.header.num_required_signatures as usize;
                        let num_readonly_signed = v0.header.num_readonly_signed_accounts as usize;
                        let num_readonly_unsigned =
                            v0.header.num_readonly_unsigned_accounts as usize;
                        if idx < num_signers {
                            idx < num_signers - num_readonly_signed
                        } else {
                            idx < num_static - num_readonly_unsigned
                        }
                    } else {
                        meta.loaded_addresses.writable.contains(key)
                    }
                },
                |_, idx| idx < v0.header.num_required_signatures as usize,
            );
        }
        VersionedMessage::V1(v1) => {
            process_instructions(
                &v1.account_keys,
                message,
                meta,
                transaction_metadata,
                &mut instructions_with_metadata,
                |_, idx| {
                    v1.is_maybe_writable_with_reserved_addresses(idx, None::<&HashSet<Pubkey>>)
                },
                |_, idx| v1.is_signer(idx),
            );
        }
    }

    instructions_with_metadata
}

fn process_instructions<F1, F2>(
    account_keys: &[Pubkey],
    message: &VersionedMessage,
    meta: &TransactionStatusMeta,
    transaction_metadata: &Arc<TransactionMetadata>,
    result: &mut Vec<(InstructionMetadata, solana_instruction::Instruction)>,
    is_writable: F1,
    is_signer: F2,
) where
    F1: Fn(&Pubkey, usize) -> bool,
    F2: Fn(&Pubkey, usize) -> bool,
{
    for (i, compiled_instruction) in message.instructions().iter().enumerate() {
        let Some(instruction) =
            build_instruction(account_keys, compiled_instruction, &is_writable, &is_signer)
        else {
            log::warn!(
                "unresolvable account in transaction {} at instruction {}, dropping the instruction and its inner instructions",
                transaction_metadata.signature,
                i,
            );
            continue;
        };
        result.push((
            InstructionMetadata {
                transaction_metadata: transaction_metadata.clone(),
                stack_height: 1,
                index: i as u32,
                absolute_path: vec![i as u8],
            },
            instruction,
        ));

        if let Some(inner_instructions) = &meta.inner_instructions {
            for inner_tx in inner_instructions {
                if inner_tx.index as usize == i {
                    let mut path_stack = [0; MAX_INSTRUCTION_STACK_DEPTH];
                    path_stack[0] = inner_tx.index;
                    let mut prev_height = 0;
                    let missing_heights = if lacks_stack_heights(inner_tx) {
                        stack_heights_from_logs(message, meta, inner_tx).unwrap_or_else(|| {
                            log::warn!(
                                "inner instructions without stack heights or matching logs in transaction {} at instruction {}, using stack height 2 for the whole group",
                                transaction_metadata.signature,
                                inner_tx.index,
                            );
                            vec![2; inner_tx.instructions.len()]
                        })
                    } else {
                        Vec::new()
                    };

                    for (position, inner_inst) in inner_tx.instructions.iter().enumerate() {
                        let stack_height = inner_inst
                            .stack_height
                            .or(missing_heights.get(position).copied());
                        let Some(stack_height) = validated_stack_height(stack_height) else {
                            log::warn!(
                                "invalid inner instruction stack height ({:?}) in transaction {} at instruction {}, dropping the remaining inner instructions of this group",
                                inner_inst.stack_height,
                                transaction_metadata.signature,
                                inner_tx.index,
                            );
                            break;
                        };
                        let Some(instruction) = build_instruction(
                            account_keys,
                            &inner_inst.instruction,
                            &is_writable,
                            &is_signer,
                        ) else {
                            log::warn!(
                                "unresolvable account in transaction {} at instruction {}, dropping the remaining inner instructions of this group",
                                transaction_metadata.signature,
                                inner_tx.index,
                            );
                            break;
                        };
                        let sibling = &mut path_stack[stack_height - 1];
                        if stack_height > prev_height {
                            *sibling = 0;
                        } else if let Some(next) = sibling.checked_add(1) {
                            *sibling = next;
                        } else {
                            log::warn!(
                                "more than 256 inner instructions under one parent in transaction {} at instruction {}, dropping the remaining inner instructions of this group",
                                transaction_metadata.signature,
                                inner_tx.index,
                            );
                            break;
                        }

                        result.push((
                            InstructionMetadata {
                                transaction_metadata: transaction_metadata.clone(),
                                stack_height: stack_height as u32,
                                index: inner_tx.index as u32,
                                absolute_path: path_stack[..stack_height].to_vec(),
                            },
                            instruction,
                        ));

                        prev_height = stack_height;
                    }
                }
            }
        }
    }
}

fn validated_stack_height(stack_height: Option<u32>) -> Option<usize> {
    match stack_height {
        Some(height) if (2..=MAX_INSTRUCTION_STACK_DEPTH as u32).contains(&height) => {
            Some(height as usize)
        }
        _ => None,
    }
}

fn build_instruction<F1, F2>(
    account_keys: &[Pubkey],
    instruction: &CompiledInstruction,
    is_writable: &F1,
    is_signer: &F2,
) -> Option<solana_instruction::Instruction>
where
    F1: Fn(&Pubkey, usize) -> bool,
    F2: Fn(&Pubkey, usize) -> bool,
{
    let program_id = *account_keys.get(instruction.program_id_index as usize)?;

    let mut accounts = Vec::with_capacity(instruction.accounts.len());
    for account_idx in &instruction.accounts {
        let key = account_keys.get(*account_idx as usize)?;
        accounts.push(AccountMeta {
            pubkey: *key,
            is_writable: is_writable(key, *account_idx as usize),
            is_signer: is_signer(key, *account_idx as usize),
        });
    }

    Some(solana_instruction::Instruction {
        program_id,
        accounts,
        data: instruction.data.clone(),
    })
}

fn validate_token_balance_pubkey(value: Option<String>, field: &str) -> CarbonResult<String> {
    let Some(value) = value else {
        return Ok(String::new());
    };

    Pubkey::from_str(&value)
        .map_err(|e| Error::Custom(format!("Invalid token balance {field} '{value}': {e}")))?;

    Ok(value)
}

pub fn transaction_metadata_from_original_meta(
    meta_original: UiTransactionStatusMeta,
) -> CarbonResult<TransactionStatusMeta> {
    Ok(TransactionStatusMeta {
        status: meta_original.status.map_err(Into::into),
        fee: meta_original.fee,
        pre_balances: meta_original.pre_balances,
        post_balances: meta_original.post_balances,
        inner_instructions: Some(
            meta_original
                .inner_instructions
                .unwrap_or_else(std::vec::Vec::new)
                .iter()
                .map(|inner_instruction_group| {
                    Ok(InnerInstructions {
                        index: inner_instruction_group.index,
                        instructions: inner_instruction_group
                            .instructions
                            .iter()
                            .map(|ui_instruction| {
                                match ui_instruction {
                                    UiInstruction::Compiled(compiled_ui_instruction) => {
                                        let decoded_data =
                                            bs58::decode(&compiled_ui_instruction.data)
                                                .into_vec()
                                                .map_err(|e| {
                                                    Error::Custom(format!(
                                                        "Invalid base58 inner instruction data (group {}): {e}",
                                                        inner_instruction_group.index
                                                    ))
                                                })?;
                                        Ok(InnerInstruction {
                                            instruction: CompiledInstruction {
                                                program_id_index: compiled_ui_instruction
                                                    .program_id_index,
                                                accounts: compiled_ui_instruction.accounts.clone(),
                                                data: decoded_data,
                                            },
                                            stack_height: compiled_ui_instruction.stack_height,
                                        })
                                    }
                                    _ => Err(Error::Custom(
                                        "inner instructions are parsed; request base64 or json encoding"
                                            .into(),
                                    )),
                                }
                            })
                            .collect::<CarbonResult<Vec<InnerInstruction>>>()?,
                    })
                })
                .collect::<CarbonResult<Vec<InnerInstructions>>>()?,
        ),
        log_messages: Some(
            meta_original
                .log_messages
                .unwrap_or_else(std::vec::Vec::new),
        ),
        pre_token_balances: Some(
            meta_original
                .pre_token_balances
                .unwrap_or_else(std::vec::Vec::new)
                .iter()
                .map(|transaction_token_balance| -> CarbonResult<TransactionTokenBalance> {
                    Ok(TransactionTokenBalance {
                        account_index: transaction_token_balance.account_index,
                        mint: transaction_token_balance.mint.clone(),
                        ui_token_amount: transaction_token_balance.ui_token_amount.clone(),
                        owner: validate_token_balance_pubkey(
                            Option::from(transaction_token_balance.owner.clone()),
                            "owner",
                        )?,
                        program_id: validate_token_balance_pubkey(
                            Option::from(transaction_token_balance.program_id.clone()),
                            "program_id",
                        )?,
                    })
                })
                .collect::<CarbonResult<Vec<TransactionTokenBalance>>>()?,
        ),
        post_token_balances: Some(
            meta_original
                .post_token_balances
                .unwrap_or_else(std::vec::Vec::new)
                .iter()
                .map(|transaction_token_balance| -> CarbonResult<TransactionTokenBalance> {
                    Ok(TransactionTokenBalance {
                        account_index: transaction_token_balance.account_index,
                        mint: transaction_token_balance.mint.clone(),
                        ui_token_amount: transaction_token_balance.ui_token_amount.clone(),
                        owner: validate_token_balance_pubkey(
                            Option::from(transaction_token_balance.owner.clone()),
                            "owner",
                        )?,
                        program_id: validate_token_balance_pubkey(
                            Option::from(transaction_token_balance.program_id.clone()),
                            "program_id",
                        )?,
                    })
                })
                .collect::<CarbonResult<Vec<TransactionTokenBalance>>>()?,
        ),
        rewards: Some(
            meta_original
                .rewards
                .unwrap_or_else(std::vec::Vec::new)
                .iter()
                .map(|rewards| Reward {
                    pubkey: rewards.pubkey.clone(),
                    lamports: rewards.lamports,
                    post_balance: rewards.post_balance,
                    reward_type: rewards.reward_type,
                    commission: rewards.commission,
                    commission_bps: rewards.commission_bps,
                })
                .collect::<Vec<Reward>>(),
        ),
        loaded_addresses: {
            let loaded = meta_original
                .loaded_addresses
                .unwrap_or_else(|| UiLoadedAddresses {
                    writable: vec![],
                    readonly: vec![],
                });
            LoadedAddresses {
                writable: loaded
                    .writable
                    .iter()
                    .map(|w| {
                        Pubkey::from_str(w).map_err(|e| {
                            Error::Custom(format!("Invalid writable loaded address: {e}"))
                        })
                    })
                    .collect::<CarbonResult<Vec<Pubkey>>>()?,
                readonly: loaded
                    .readonly
                    .iter()
                    .map(|r| {
                        Pubkey::from_str(r).map_err(|e| {
                            Error::Custom(format!("Invalid readonly loaded address: {e}"))
                        })
                    })
                    .collect::<CarbonResult<Vec<Pubkey>>>()?,
            }
        },
        return_data: meta_original
            .return_data
            .map(|return_data| -> CarbonResult<TransactionReturnData> {
                Ok(TransactionReturnData {
                    program_id: return_data
                        .program_id
                        .parse::<Pubkey>()
                        .map_err(|e| {
                            Error::Custom(format!("Invalid return data program id: {e}"))
                        })?,
                    data: base64::Engine::decode(
                        &base64::engine::general_purpose::STANDARD,
                        return_data.data.0,
                    )
                    .map_err(|e| Error::Custom(format!("Invalid return data: {e}")))?,
                })
            })
            .transpose()?,
        compute_units_consumed: meta_original
            .compute_units_consumed
            .map(|compute_unit_consumed| compute_unit_consumed)
            .or(None),
        cost_units: meta_original.cost_units.into(),
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::instruction::{InstructionsWithMetadata, NestedInstructions},
        carbon_test_utils::base58_deserialize,
        solana_account_decoder_client_types::token::UiTokenAmount,
        solana_hash::Hash,
        solana_message::{
            legacy::Message,
            v0::{self, MessageAddressTableLookup},
            v1::{self, TransactionConfig},
            MessageHeader,
        },
        solana_signature::Signature,
        solana_transaction::versioned::VersionedTransaction,
        std::vec,
    };

    #[test]
    fn test_transaction_metadata_from_original_meta_simple() {
        // Arrange
        let expected_tx_meta = TransactionStatusMeta {
            status: Ok(()),
            fee: 9000,
            pre_balances: vec![
                323078186,
                2039280,
                3320301592555,
                68596164896,
                446975391774,
                1019603,
                2039280,
                1,
                1141440,
                1,
                731913600,
                934087680,
                3695760,
                1461600
            ],
            post_balances: vec![
                321402879,
                2039280,
                3320301602394,
                68597804804,
                446975398334,
                1029603,
                2039280,
                1,
                1141440,
                1,
                731913600,
                934087680,
                3695760,
                1461600,
            ],
            cost_units: None,
            inner_instructions: Some(vec![
                InnerInstructions{
                    index: 1,
                    instructions: vec![
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 11,
                                accounts: vec![
                                    1,
                                    13,
                                    6,
                                    3
                                ],
                                data: base58_deserialize::ix_data("hDDqy4KAEGx3J") 
                            },
                            stack_height: Some(2),
                        },
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 7,
                                accounts: vec![
                                    0,
                                    3
                                ],
                                data: base58_deserialize::ix_data("3Bxs4ezjpW22kuoV") 
                            },
                            stack_height: Some(2),
                        },
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 7,
                                accounts: vec![
                                    0,
                                    2
                                ],
                                data: base58_deserialize::ix_data("3Bxs4KSwSHEiNiN3") 
                            },
                            stack_height: Some(2),
                        },
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 7,
                                accounts: vec![
                                    0,
                                    4
                                ],
                                data: base58_deserialize::ix_data("3Bxs4TdopiUbobUj") 
                            },
                            stack_height: Some(2),
                        },
                    ],
            }
            ]),
            log_messages: Some(vec![
                "Program ComputeBudget111111111111111111111111111111 invoke [1]",
                "Program ComputeBudget111111111111111111111111111111 success",
                "Program MoonCVVNZFSYkqNXP6bxHLPL6QQJiMagDL3qcqUQTrG invoke [1]",
                "Program log: Instruction: Buy",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA invoke [2]",
                "Program log: Instruction: TransferChecked",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA consumed 6147 of 370747 compute units",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA success",
                "Program 11111111111111111111111111111111 invoke [2]",
                "Program 11111111111111111111111111111111 success",
                "Program 11111111111111111111111111111111 invoke [2]",
                "Program 11111111111111111111111111111111 success",
                "Program 11111111111111111111111111111111 invoke [2]",
                "Program 11111111111111111111111111111111 success",
                "Program log: Transfering collateral from buyer to curve account: 1639908, Helio fee: 6560, Dex fee: 9839",
                "Program data: vdt/007mYe5XD5Rn8AQAAOQFGQAAAAAAbyYAAAAAAACgGQAAAAAAAAAGZYutIlwKL4hMgKVUfMrwNkmY1Lx+bGF8yTqY+mFm7CM5km+SaKcGm4hX/quBhPtof2NGGMA12sQ53BrrO1WYoPAAAAAAAc/9l+YGhwgMeWNsZs3HFBi8RjvPXd5tjX5Jv9YfHhgWAAUAAAB0cmFkZQ==",
                "Program MoonCVVNZFSYkqNXP6bxHLPL6QQJiMagDL3qcqUQTrG consumed 44550 of 399850 compute units",
                "Program MoonCVVNZFSYkqNXP6bxHLPL6QQJiMagDL3qcqUQTrG success",
                "Program 11111111111111111111111111111111 invoke [1]",
                "Program 11111111111111111111111111111111 success"
            ].into_iter().map(|s| s.to_string()).collect()),
            pre_token_balances: Some(vec![
                TransactionTokenBalance {
                    account_index:1,
                    mint:"3cBFsM1wosTJi9yun6kcHhYHyJcut1MNQY28zjC4moon".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(253495663.57641867),
                        decimals: 9,
                        amount: "253495663576418647".to_owned(),
                        ui_amount_string: "253495663.576418647".to_owned(),
                    },
                    owner: "4CYhuDhT4c9ATZpJceoQG8Du4vCjf5ZKvxsyXpJoVub4".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:6,
                    mint:"3cBFsM1wosTJi9yun6kcHhYHyJcut1MNQY28zjC4moon".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(2266244.543486133),
                        decimals: 9,
                        amount: "2266244543486133".to_owned(),
                        ui_amount_string: "2266244.543486133".to_owned(),
                    },
                    owner: "Ezug1uk7oTEULvBcXCngdZuJDmZ8Ed2TKY4oov4GmLLm".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
            ]),
            post_token_balances: Some(vec![
                TransactionTokenBalance {
                    account_index:1,
                    mint:"3cBFsM1wosTJi9yun6kcHhYHyJcut1MNQY28zjC4moon".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(253490233.0),
                        decimals: 9,
                        amount: "253490233000000000".to_owned(),
                        ui_amount_string: "253490233".to_owned(),
                    },
                    owner: "4CYhuDhT4c9ATZpJceoQG8Du4vCjf5ZKvxsyXpJoVub4".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:6,
                    mint:"3cBFsM1wosTJi9yun6kcHhYHyJcut1MNQY28zjC4moon".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(2271675.11990478),
                        decimals: 9,
                        amount: "2271675119904780".to_owned(),
                        ui_amount_string: "2271675.11990478".to_owned(),
                    },
                    owner: "Ezug1uk7oTEULvBcXCngdZuJDmZ8Ed2TKY4oov4GmLLm".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
            ]),
            rewards: Some(vec![]),
            loaded_addresses: LoadedAddresses {
                writable: vec![],
                readonly: vec![],
            },
            return_data: None,
            compute_units_consumed: Some(44850),
        };
        // Act
        let tx_meta_status =
            carbon_test_utils::read_transaction_meta("tests/fixtures/simple_tx.json")
                .expect("read fixture");

        let original_tx_meta = transaction_metadata_from_original_meta(tx_meta_status)
            .expect("transaction metadata from original meta");
        let transaction_update = TransactionUpdate {
            signature: Signature::default(),
            transaction: VersionedTransaction {
                signatures: vec![Signature::default()],
                message: VersionedMessage::Legacy(Message {
                    header: MessageHeader::default(),
                    account_keys: vec![
                        Pubkey::from_str_const("Ezug1uk7oTEULvBcXCngdZuJDmZ8Ed2TKY4oov4GmLLm"),
                        Pubkey::from_str_const("5Zg9kJdzYFKwS4hLzF1QvvNBYyUNpn9YWxYp6HVMknJt"),
                        Pubkey::from_str_const("3udvfL24waJcLhskRAsStNMoNUvtyXdxrWQz4hgi953N"),
                        Pubkey::from_str_const("4CYhuDhT4c9ATZpJceoQG8Du4vCjf5ZKvxsyXpJoVub4"),
                        Pubkey::from_str_const("5K5RtTWzzLp4P8Npi84ocf7F1vBsAu29N1irG4iiUnzt"),
                        Pubkey::from_str_const("ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49"),
                        Pubkey::from_str_const("6FqNPPA4W1nuvL1BHGhusSHjdNa4qJBoXyRKggAh9pb9"),
                        Pubkey::from_str_const("11111111111111111111111111111111"),
                        Pubkey::from_str_const("MoonCVVNZFSYkqNXP6bxHLPL6QQJiMagDL3qcqUQTrG"),
                        Pubkey::from_str_const("ComputeBudget111111111111111111111111111111"),
                        Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"),
                        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"),
                        Pubkey::from_str_const("36Eru7v11oU5Pfrojyn5oY3nETA1a1iqsw2WUu6afkM9"),
                        Pubkey::from_str_const("3cBFsM1wosTJi9yun6kcHhYHyJcut1MNQY28zjC4moon"),
                    ],
                    recent_blockhash: Hash::default(),
                    instructions: vec![
                        CompiledInstruction {
                            program_id_index: 9,
                            accounts: vec![],
                            data: base58_deserialize::ix_data("3GAG5eogvTjV"),
                        },
                        CompiledInstruction {
                            program_id_index: 8,
                            accounts: vec![0, 6, 3, 1, 2, 4, 5, 12, 11, 10, 7],
                            data: base58_deserialize::ix_data(
                                "XJqfG9ATWCDptdf7vx8UxGEDKxSPzetbnXg1wZsUpasa7",
                            ),
                        },
                        CompiledInstruction {
                            program_id_index: 7,
                            accounts: vec![],
                            data: base58_deserialize::ix_data("3GAG5eogvTjV"),
                        },
                    ],
                }),
            },
            meta: original_tx_meta.clone(),
            is_vote: false,
            slot: 123,
            index: Some(0),
            block_time: Some(123),
            block_hash: Hash::from_str("9bit9vXNX9HyHwL89aGDNmk3vbyAM96nvb6F4SaoM1CU").ok(),
            bank_id: None,
        };
        let transaction_metadata = transaction_update
            .clone()
            .try_into()
            .expect("transaction metadata");
        let instructions_with_metadata: InstructionsWithMetadata =
            extract_instructions_with_metadata(
                &Arc::new(transaction_metadata),
                &transaction_update,
            )
            .expect("extract instructions with metadata");

        let nested_instructions: NestedInstructions = instructions_with_metadata.into();

        // Assert
        assert_eq!(original_tx_meta, expected_tx_meta);
        assert_eq!(nested_instructions.len(), 3);
        assert_eq!(nested_instructions[0].inner_instructions.len(), 0);
        assert_eq!(nested_instructions[1].inner_instructions.len(), 4);
        assert_eq!(nested_instructions[2].inner_instructions.len(), 0);
    }

    #[test]
    fn test_extract_instructions_skips_inner_group_after_invalid_stack_height() {
        let build_update = |stack_heights: Vec<Option<u32>>| {
            let payer = Pubkey::new_unique();
            let program = Pubkey::new_unique();
            let instruction = CompiledInstruction {
                program_id_index: 1,
                accounts: vec![0],
                data: vec![],
            };
            TransactionUpdate {
                signature: Signature::default(),
                transaction: VersionedTransaction {
                    signatures: vec![Signature::default()],
                    message: VersionedMessage::Legacy(Message {
                        header: MessageHeader::default(),
                        account_keys: vec![payer, program],
                        recent_blockhash: Hash::default(),
                        instructions: vec![instruction.clone()],
                    }),
                },
                meta: TransactionStatusMeta {
                    inner_instructions: Some(vec![InnerInstructions {
                        index: 0,
                        instructions: stack_heights
                            .into_iter()
                            .map(|stack_height| InnerInstruction {
                                instruction: instruction.clone(),
                                stack_height,
                            })
                            .collect(),
                    }]),
                    ..Default::default()
                },
                is_vote: false,
                slot: 1,
                index: None,
                block_time: None,
                block_hash: None,
                bank_id: None,
            }
        };
        let extract = |stack_heights: Vec<Option<u32>>| {
            extract_instructions_with_metadata(
                &Arc::new(TransactionMetadata::default()),
                &build_update(stack_heights),
            )
            .expect("extract instructions with metadata")
        };

        assert_eq!(extract(vec![None]).len(), 2);
        assert_eq!(extract(vec![None, Some(2)]).len(), 1);
        assert_eq!(extract(vec![Some(1)]).len(), 1);
        assert_eq!(
            extract(vec![Some(MAX_INSTRUCTION_STACK_DEPTH as u32 + 1)]).len(),
            1
        );
        assert_eq!(extract(vec![Some(2)]).len(), 2);
        assert_eq!(
            extract(vec![Some(MAX_INSTRUCTION_STACK_DEPTH as u32)]).len(),
            2
        );

        let partial = extract(vec![Some(2), None, Some(2)]);
        assert_eq!(partial.len(), 2);
        assert_eq!(partial[0].0.absolute_path, vec![0]);
        assert_eq!(partial[1].0.absolute_path, vec![0, 0]);
    }

    fn update_without_stack_heights(
        programs: &[Pubkey],
        top_level: &[u8],
        groups: &[(u8, &[u8])],
        logs: Option<Vec<String>>,
    ) -> TransactionUpdate {
        let instruction = |program_id_index: u8| CompiledInstruction {
            program_id_index,
            accounts: vec![],
            data: vec![],
        };
        TransactionUpdate {
            signature: Signature::default(),
            transaction: VersionedTransaction {
                signatures: vec![Signature::default()],
                message: VersionedMessage::Legacy(Message {
                    header: MessageHeader::default(),
                    account_keys: programs.to_vec(),
                    recent_blockhash: Hash::default(),
                    instructions: top_level.iter().copied().map(instruction).collect(),
                }),
            },
            meta: TransactionStatusMeta {
                inner_instructions: Some(
                    groups
                        .iter()
                        .map(|(index, programs)| InnerInstructions {
                            index: *index,
                            instructions: programs
                                .iter()
                                .map(|program| InnerInstruction {
                                    instruction: instruction(*program),
                                    stack_height: None,
                                })
                                .collect(),
                        })
                        .collect(),
                ),
                log_messages: logs,
                ..Default::default()
            },
            is_vote: false,
            slot: 1,
            index: None,
            block_time: None,
            block_hash: None,
            bank_id: None,
        }
    }

    fn extracted_paths(update: &TransactionUpdate) -> Vec<Vec<u8>> {
        extract_instructions_with_metadata(&Arc::new(TransactionMetadata::default()), update)
            .expect("extract instructions with metadata")
            .into_iter()
            .map(|(metadata, _)| {
                assert_eq!(metadata.stack_height as usize, metadata.absolute_path.len());
                metadata.absolute_path
            })
            .collect()
    }

    #[test]
    fn test_extract_instructions_takes_missing_stack_heights_from_logs() {
        let precompile = Pubkey::from_str_const("Ed25519SigVerify111111111111111111111111111");
        let [router, swap, token, loader] = [(); 4].map(|_| Pubkey::new_unique());
        let groups: [(u8, &[u8]); 3] = [(1, &[4]), (2, &[2, 3, 3, 3]), (3, &[2, 3])];
        let invoke = |program: Pubkey, depth: u8| format!("Program {program} invoke [{depth}]");
        let logs = [
            invoke(swap, 2),
            invoke(router, 1),
            invoke(router, 1),
            invoke(swap, 2),
            invoke(token, 3),
            "Program log: invoke [1]".to_string(),
            invoke(token, 3),
            invoke(token, 2),
            invoke(router, 1),
            invoke(swap, 2),
            invoke(token, 3),
        ];
        let paths = |logs: Option<Vec<String>>| {
            extracted_paths(&update_without_stack_heights(
                &[precompile, router, swap, token, loader],
                &[0, 1, 1, 1],
                &groups,
                logs,
            ))
        };

        assert_eq!(
            paths(Some(logs.to_vec())),
            vec![
                vec![0],
                vec![1],
                vec![1, 0],
                vec![2],
                vec![2, 0],
                vec![2, 0, 0],
                vec![2, 0, 1],
                vec![2, 1],
                vec![3],
                vec![3, 0],
                vec![3, 0, 0],
            ]
        );

        let flat = vec![
            vec![0],
            vec![1],
            vec![1, 0],
            vec![2],
            vec![2, 0],
            vec![2, 1],
            vec![2, 2],
            vec![2, 3],
            vec![3],
            vec![3, 0],
            vec![3, 1],
        ];
        let truncated = [&logs[..5], &["Log truncated".to_string()]].concat();
        let other_programs = logs.map(|log| log.replace(&token.to_string(), &swap.to_string()));
        assert_eq!(paths(None), flat);
        assert_eq!(paths(Some(truncated)), flat);
        assert_eq!(paths(Some(other_programs.to_vec())), flat);
    }

    #[test]
    fn test_extract_instructions_stops_at_256_inner_instructions_under_one_parent() {
        let update =
            update_without_stack_heights(&[Pubkey::new_unique()], &[0], &[(0, &[0; 300])], None);

        let paths = extracted_paths(&update);

        assert_eq!(paths.len(), 257);
        assert_eq!(paths.iter().collect::<HashSet<_>>().len(), 257);
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_rejects_parsed_inner_instructions() {
        let meta: UiTransactionStatusMeta = serde_json::from_value(serde_json::json!({
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "innerInstructions": [{
                "index": 0,
                "instructions": [{
                    "program": "spl-memo",
                    "programId": "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",
                    "parsed": "gm",
                    "stackHeight": 2
                }]
            }]
        }))
        .expect("deserialize meta");

        assert!(matches!(
            transaction_metadata_from_original_meta(meta),
            Err(Error::Custom(message)) if message.contains("inner instructions are parsed")
        ));
    }

    #[test]
    fn test_extract_instructions_skips_instructions_with_unresolvable_accounts() {
        let instruction = |program_id_index: u8, accounts: Vec<u8>| CompiledInstruction {
            program_id_index,
            accounts,
            data: vec![],
        };
        let transaction_update = TransactionUpdate {
            signature: Signature::default(),
            transaction: VersionedTransaction {
                signatures: vec![Signature::default()],
                message: VersionedMessage::Legacy(Message {
                    header: MessageHeader::default(),
                    account_keys: vec![Pubkey::new_unique(), Pubkey::new_unique()],
                    recent_blockhash: Hash::default(),
                    instructions: vec![
                        instruction(1, vec![0]),
                        instruction(1, vec![0, 9, 0]),
                        instruction(9, vec![0]),
                        instruction(1, vec![0]),
                    ],
                }),
            },
            meta: TransactionStatusMeta {
                inner_instructions: Some(vec![InnerInstructions {
                    index: 0,
                    instructions: [vec![0], vec![9], vec![0]]
                        .into_iter()
                        .map(|accounts| InnerInstruction {
                            instruction: instruction(1, accounts),
                            stack_height: Some(2),
                        })
                        .collect(),
                }]),
                ..Default::default()
            },
            is_vote: false,
            slot: 1,
            index: None,
            block_time: None,
            block_hash: None,
            bank_id: None,
        };

        let extracted = extract_instructions_with_metadata(
            &Arc::new(TransactionMetadata::default()),
            &transaction_update,
        )
        .expect("extract instructions with metadata");

        let paths: Vec<_> = extracted
            .iter()
            .map(|(metadata, _)| metadata.absolute_path.clone())
            .collect();
        assert_eq!(paths, vec![vec![0], vec![0, 0], vec![3]]);
    }

    #[test]
    fn test_extract_instructions_v1_preserves_config_and_resolves_inline_accounts() {
        let payer = Pubkey::new_unique();
        let readonly_signer = Pubkey::new_unique();
        let writable_account = Pubkey::new_unique();
        let readonly_account = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let config = TransactionConfig::empty()
            .with_priority_fee(42)
            .with_compute_unit_limit(500_000)
            .with_loaded_accounts_data_size_limit(64 * 1024)
            .with_heap_size(64 * 1024);
        let top_level_instruction = CompiledInstruction {
            program_id_index: 4,
            accounts: vec![0, 1, 2, 3],
            data: vec![1, 2, 3],
        };
        let inner_instruction = CompiledInstruction {
            program_id_index: 4,
            accounts: vec![2, 3, 1],
            data: vec![4, 5, 6],
        };
        let transaction_update = TransactionUpdate {
            signature: Signature::default(),
            transaction: VersionedTransaction {
                signatures: vec![Signature::default(), Signature::default()],
                message: VersionedMessage::V1(v1::Message::new(
                    MessageHeader {
                        num_required_signatures: 2,
                        num_readonly_signed_accounts: 1,
                        num_readonly_unsigned_accounts: 2,
                    },
                    config,
                    Hash::default(),
                    vec![
                        payer,
                        readonly_signer,
                        writable_account,
                        readonly_account,
                        program,
                    ],
                    vec![top_level_instruction],
                )),
            },
            meta: TransactionStatusMeta {
                inner_instructions: Some(vec![InnerInstructions {
                    index: 0,
                    instructions: vec![InnerInstruction {
                        instruction: inner_instruction,
                        stack_height: Some(2),
                    }],
                }]),
                ..Default::default()
            },
            is_vote: false,
            slot: 1,
            index: Some(0),
            block_time: None,
            block_hash: None,
            bank_id: None,
        };
        let transaction_metadata: TransactionMetadata = transaction_update
            .clone()
            .try_into()
            .expect("transaction metadata");

        assert_eq!(transaction_metadata.fee_payer, payer);
        let VersionedMessage::V1(metadata_message) = &transaction_metadata.message else {
            panic!("expected V1 transaction metadata");
        };
        assert_eq!(metadata_message.config, config);

        let instructions = extract_instructions_with_metadata(
            &Arc::new(transaction_metadata),
            &transaction_update,
        )
        .expect("extract V1 instructions with metadata");

        assert_eq!(instructions.len(), 2);

        let (top_level_metadata, top_level) = &instructions[0];
        assert_eq!(top_level_metadata.stack_height, 1);
        assert_eq!(top_level_metadata.absolute_path, vec![0]);
        assert_eq!(top_level.program_id, program);
        assert_eq!(top_level.data, vec![1, 2, 3]);
        assert_eq!(
            top_level.accounts,
            vec![
                AccountMeta {
                    pubkey: payer,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: readonly_signer,
                    is_signer: true,
                    is_writable: false,
                },
                AccountMeta {
                    pubkey: writable_account,
                    is_signer: false,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: readonly_account,
                    is_signer: false,
                    is_writable: false,
                },
            ]
        );

        let (inner_metadata, inner) = &instructions[1];
        assert_eq!(inner_metadata.stack_height, 2);
        assert_eq!(inner_metadata.absolute_path, vec![0, 0]);
        assert_eq!(inner.program_id, program);
        assert_eq!(inner.data, vec![4, 5, 6]);
        assert_eq!(
            inner.accounts,
            vec![
                AccountMeta {
                    pubkey: writable_account,
                    is_signer: false,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: readonly_account,
                    is_signer: false,
                    is_writable: false,
                },
                AccountMeta {
                    pubkey: readonly_signer,
                    is_signer: true,
                    is_writable: false,
                },
            ]
        );
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_cpi() {
        // Arrange
        let expected_tx_meta = TransactionStatusMeta {
            status: Ok(()),
            fee: 80000,
            pre_balances: vec![
                64472129,
                2039280,
                2039280,
                71437440,
                2039280,
                1,
                1141440,
                7775404600,
                117416465239,
                731913600,
                71437440,
                23385600,
                71437440,
                7182750,
                2039280,
                2039280,
                1141440,
                1,
                934087680,
                4000000
            ],
            post_balances: vec![
                64392129,
                2039280,
                2039280,
                71437440,
                2039280,
                1,
                1141440,
                7775404600,
                117416465239,
                731913600,
                71437440,
                23385600,
                71437440,
                7182750,
                2039280,
                2039280,
                1141440,
                1,
                934087680,
                4000000
            ],
            cost_units: None,
            inner_instructions: Some(vec![
                InnerInstructions {
                    index: 3,
                    instructions: vec![
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 16,
                                accounts: vec![
                                    13,
                                    16,
                                    14,
                                    15,
                                    1,
                                    2,
                                    7,
                                    8,
                                    11,
                                    16,
                                    0,
                                    18,
                                    18,
                                    19,
                                    16,
                                    3,
                                    10,
                                    12,
                                ],
                                data: base58_deserialize::ix_data("PgQWtn8oziwqoZL8sWNwT7LtzLzAUp8MM") 
                            },
                            stack_height: Some(2),
                        },
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 18,
                                accounts: vec![
                                    1,
                                    8,
                                    15,
                                    0,
                                ],
                                data: base58_deserialize::ix_data("gD28Qcm8qkpHv") 
                            },
                            stack_height: Some(3),
                        },
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 18,
                                accounts: vec![
                                    14,
                                    7,
                                    2,
                                    13,
                                ],
                                data: base58_deserialize::ix_data("hLZYKissEeFUU") 
                            },
                            stack_height: Some(3),
                        },
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 16,
                                accounts: vec![
                                    19,
                                ],
                                data: base58_deserialize::ix_data("yCGxBopjnVNQkNP5usq1PonMQAFjN4WpP7MXQHZjf7XRFvuZeLCkVHy966UtS1VyTsN9u6oGPC5aaYqLj5UXxLj8FaCJccaibatRPgkX95PDrzwLBhZE43gcsTwwccBuEd67YuWJsM1j7tXo5ntSaTWRsfuaqkkoaCDDeidPunPSTBRUY68Hw5oFnYhUcG5CUEPWmM") 
                            },
                            stack_height: Some(3),
                        },
                        InnerInstruction{
                            instruction: CompiledInstruction{
                                program_id_index: 18,
                                accounts: vec![
                                    1,
                                    8,
                                    4,
                                    0,
                                ],
                                data: base58_deserialize::ix_data("heASn5ozzjZrp") 
                            },
                            stack_height: Some(2),
                        },
                    ],
                }
            ]),
            log_messages: Some(vec![
                "Program ComputeBudget111111111111111111111111111111 invoke [1]",
                "Program ComputeBudget111111111111111111111111111111 success",
                "Program ComputeBudget111111111111111111111111111111 invoke [1]",
                "Program ComputeBudget111111111111111111111111111111 success",
                "Program ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL invoke [1]",
                "Program log: CreateIdempotent",
                "Program ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL consumed 4338 of 191700 compute units",
                "Program ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL success",
                "Program 6m2CDdhRgxpH4WjvdzxAYbGxwdGUz5MziiL5jek2kBma invoke [1]",
                "Program log: Instruction: CommissionSplSwap2",
                "Program log: order_id: 105213",
                "Program log: AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB",
                "Program log: 7i5KKsX2weiTkry7jA4ZwSuXGhs5eJBEjY8vVxR4pfRx",
                "Program log: 7Z2QzVa3q7r7m84nuez9eRn2u3oCUeg9D1bzdRvNFdxN",
                "Program log: 7Z2QzVa3q7r7m84nuez9eRn2u3oCUeg9D1bzdRvNFdxN",
                "Program log: before_source_balance: 9452950000000, before_destination_balance: 573930799366, amount_in: 9372599925000, expect_amount_out: 1700985700449, min_return: 1680573872044",
                "Program log: Dex::MeteoraDlmm amount_in: 9372599925000, offset: 0",
                "Program log: BMCheVSdKZ6rxsoJ1MChA5HQRtk5pz4QkCLs7MXFkvZJ",
                "Program LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo invoke [2]",
                "Program log: Instruction: Swap",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA invoke [3]",
                "Program log: Instruction: TransferChecked",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA consumed 6173 of 112532 compute units",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA success",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA invoke [3]",
                "Program log: Instruction: TransferChecked",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA consumed 6147 of 102925 compute units",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA success",
                "Program LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo invoke [3]",
                "Program LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo consumed 2134 of 93344 compute units",
                "Program LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo success",
                "Program LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo consumed 63904 of 153546 compute units",
                "Program LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo success",
                "Program data: QMbN6CYIceINCDl9OoYIAABhAKYKjAEAAA==",
                "Program log: SwapEvent { dex: MeteoraDlmm, amount_in: 9372599925000, amount_out: 1700985700449 }",
                "Program log: 6VRWsRGxnJFg7y4ck3NBsBPQ5SLkCtkH3tTioJkEby3b",
                "Program log: AADrz4o64xxynMr8tochpqAYevmySvsEhjAgKEXNcjnd",
                "Program log: after_source_balance: 80350075000, after_destination_balance: 2274916499815, source_token_change: 9372599925000, destination_token_change: 1700985700449",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA invoke [2]",
                "Program log: Instruction: TransferChecked",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA consumed 6173 of 76109 compute units",
                "Program TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA success",
                "Program log: commission_direction: true, commission_amount: 80350075000",
                "Program 6m2CDdhRgxpH4WjvdzxAYbGxwdGUz5MziiL5jek2kBma consumed 118873 of 187362 compute units",
                "Program 6m2CDdhRgxpH4WjvdzxAYbGxwdGUz5MziiL5jek2kBma success"
            ].into_iter().map(|s| s.to_string()).collect()),
            pre_token_balances: Some(vec![
                TransactionTokenBalance {
                    account_index:1,
                    mint:"AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(9452.95),
                        decimals: 9,
                        amount: "9452950000000".to_owned(),
                        ui_amount_string: "9452.95".to_owned(),
                    },
                    owner: "7Z2QzVa3q7r7m84nuez9eRn2u3oCUeg9D1bzdRvNFdxN".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:2,
                    mint:"7i5KKsX2weiTkry7jA4ZwSuXGhs5eJBEjY8vVxR4pfRx".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(573.930799366),
                        decimals: 9,
                        amount: "573930799366".to_owned(),
                        ui_amount_string: "573.930799366".to_owned(),
                    },
                    owner: "7Z2QzVa3q7r7m84nuez9eRn2u3oCUeg9D1bzdRvNFdxN".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:4,
                    mint:"AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(357.387320573),
                        decimals: 9,
                        amount: "357387320573".to_owned(),
                        ui_amount_string: "357.387320573".to_owned(),
                    },
                    owner: "8psNvWTrdNTiVRNzAgsou9kETXNJm2SXZyaKuJraVRtf".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:14,
                    mint:"7i5KKsX2weiTkry7jA4ZwSuXGhs5eJBEjY8vVxR4pfRx".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(108469.853556668),
                        decimals: 9,
                        amount: "108469853556668".to_owned(),
                        ui_amount_string: "108469.853556668".to_owned(),
                    },
                    owner: "BMCheVSdKZ6rxsoJ1MChA5HQRtk5pz4QkCLs7MXFkvZJ".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:15,
                    mint:"AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(176698.438078034),
                        decimals: 9,
                        amount: "176698438078034".to_owned(),
                        ui_amount_string: "176698.438078034".to_owned(),
                    },
                    owner: "BMCheVSdKZ6rxsoJ1MChA5HQRtk5pz4QkCLs7MXFkvZJ".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
            ]),
            post_token_balances: Some(vec![
                TransactionTokenBalance {
                    account_index:1,
                    mint:"AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: None,
                        decimals: 9,
                        amount: "0".to_owned(),
                        ui_amount_string: "0".to_owned(),
                    },
                    owner: "7Z2QzVa3q7r7m84nuez9eRn2u3oCUeg9D1bzdRvNFdxN".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:2,
                    mint:"7i5KKsX2weiTkry7jA4ZwSuXGhs5eJBEjY8vVxR4pfRx".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some( 2274.916499815),
                        decimals: 9,
                        amount: "2274916499815".to_owned(),
                        ui_amount_string: "2274.916499815".to_owned(),
                    },
                    owner: "7Z2QzVa3q7r7m84nuez9eRn2u3oCUeg9D1bzdRvNFdxN".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:4,
                    mint:"AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(437.737395573),
                        decimals: 9,
                        amount: "437737395573".to_owned(),
                        ui_amount_string: "437.737395573".to_owned(),
                    },
                    owner: "8psNvWTrdNTiVRNzAgsou9kETXNJm2SXZyaKuJraVRtf".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:14,
                    mint:"7i5KKsX2weiTkry7jA4ZwSuXGhs5eJBEjY8vVxR4pfRx".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(106768.867856219),
                        decimals: 9,
                        amount: "106768867856219".to_owned(),
                        ui_amount_string: "106768.867856219".to_owned(),
                    },
                    owner: "BMCheVSdKZ6rxsoJ1MChA5HQRtk5pz4QkCLs7MXFkvZJ".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
                TransactionTokenBalance {
                    account_index:15,
                    mint:"AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB".to_owned(),
                    ui_token_amount: UiTokenAmount {
                        ui_amount: Some(186071.038003034),
                        decimals: 9,
                        amount: "186071038003034".to_owned(),
                        ui_amount_string: "186071.038003034".to_owned(),
                    },
                    owner: "BMCheVSdKZ6rxsoJ1MChA5HQRtk5pz4QkCLs7MXFkvZJ".to_owned(),
                    program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_owned(),
                },
            ]),
            rewards: Some(vec![]),
            loaded_addresses: LoadedAddresses {
                writable: vec![
                    Pubkey::from_str_const("12QvTU4Z7XdxT16mSYU8rE2n9CpXpvunHiZrfySaf7h8"),
                    Pubkey::from_str_const("76TaSYC4LuopNGf5apJUXMG2MDfcQMHiw6SMX93VYQGp"),
                    Pubkey::from_str_const("7q4JPakWqK7UrjRsTNoYXMNeBYKP3WKawNcHYzidTaav"),
                    Pubkey::from_str_const("BMCheVSdKZ6rxsoJ1MChA5HQRtk5pz4QkCLs7MXFkvZJ"),
                    Pubkey::from_str_const("GqXFYwijuNaKRQgtrVrJkDGXorPcZwX7Vyd4jDsuxW9J"),
                    Pubkey::from_str_const("JBbKXBC4yBco9BfChDaf5GHd8hyLbjASeLxFCwGCH99a"),
                    Pubkey::from_str_const("LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo")
                ],
                readonly: vec![
                    Pubkey::from_str_const("11111111111111111111111111111111"),
                    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"),
                    Pubkey::from_str_const("D1ZN9Wj1fRSUQfCjhvnu1hqDMT7hzjzBBpi12nVniYD6"),
                ],
            },
            return_data: None,
            compute_units_consumed: Some(123511),
        };

        // Act
        let tx_meta_status = carbon_test_utils::read_transaction_meta("tests/fixtures/cpi_tx.json")
            .expect("read fixture");
        let original_tx_meta = transaction_metadata_from_original_meta(tx_meta_status)
            .expect("transaction metadata from original meta");
        let transaction_update = TransactionUpdate {
            signature: Signature::default(),
            transaction: VersionedTransaction {
                signatures: vec![Signature::default()],
                message: VersionedMessage::V0(v0::Message {
                    header: MessageHeader::default(),
                    account_keys: vec![
                        Pubkey::from_str_const("7Z2QzVa3q7r7m84nuez9eRn2u3oCUeg9D1bzdRvNFdxN"),
                        Pubkey::from_str_const("6VRWsRGxnJFg7y4ck3NBsBPQ5SLkCtkH3tTioJkEby3b"),
                        Pubkey::from_str_const("AADrz4o64xxynMr8tochpqAYevmySvsEhjAgKEXNcjnd"),
                        Pubkey::from_str_const("EuGVLjHv1K1YVxmcukLYMBjGB7YXy5hxbJ2z4LeDLUfQ"),
                        Pubkey::from_str_const("FDxb6WnUHrSsz9zwKqneC5JXVmrRgPySBjf6WfNfFyrM"),
                        Pubkey::from_str_const("ComputeBudget111111111111111111111111111111"),
                        Pubkey::from_str_const("6m2CDdhRgxpH4WjvdzxAYbGxwdGUz5MziiL5jek2kBma"),
                        Pubkey::from_str_const("7i5KKsX2weiTkry7jA4ZwSuXGhs5eJBEjY8vVxR4pfRx"),
                        Pubkey::from_str_const("AFbX8oGjGpmVFywbVouvhQSRmiW2aR1mohfahi4Y2AdB"),
                        Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"),
                        Pubkey::from_str_const("12QvTU4Z7XdxT16mSYU8rE2n9CpXpvunHiZrfySaf7h8"),
                        Pubkey::from_str_const("76TaSYC4LuopNGf5apJUXMG2MDfcQMHiw6SMX93VYQGp"),
                        Pubkey::from_str_const("7q4JPakWqK7UrjRsTNoYXMNeBYKP3WKawNcHYzidTaav"),
                        Pubkey::from_str_const("BMCheVSdKZ6rxsoJ1MChA5HQRtk5pz4QkCLs7MXFkvZJ"),
                        Pubkey::from_str_const("GqXFYwijuNaKRQgtrVrJkDGXorPcZwX7Vyd4jDsuxW9J"),
                        Pubkey::from_str_const("JBbKXBC4yBco9BfChDaf5GHd8hyLbjASeLxFCwGCH99a"),
                        Pubkey::from_str_const("LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo"),
                        Pubkey::from_str_const("11111111111111111111111111111111"),
                        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"),
                        Pubkey::from_str_const("D1ZN9Wj1fRSUQfCjhvnu1hqDMT7hzjzBBpi12nVniYD6"),
                    ],
                    recent_blockhash: Hash::default(),
                    instructions: vec![
                        CompiledInstruction {
                            program_id_index: 5,
                            accounts: vec![],
                            data: base58_deserialize::ix_data("3GAG5eogvTjV"),
                        },
                        CompiledInstruction {
                            program_id_index: 5,
                            accounts: vec![],
                            data: base58_deserialize::ix_data("3GAG5eogvTjV"),
                        },
                        CompiledInstruction {
                            program_id_index: 9,
                            accounts: vec![],
                            data: base58_deserialize::ix_data("3GAG5eogvTjV"),
                        },
                        CompiledInstruction {
                            program_id_index: 8,
                            accounts: vec![],
                            data: base58_deserialize::ix_data(
                                "XJqfG9ATWCDptdf7vx8UxGEDKxSPzetbnXg1wZsUpasa7",
                            ),
                        },
                    ],
                    address_table_lookups: vec![
                        MessageAddressTableLookup {
                            account_key: Pubkey::from_str_const(
                                "FfMiwAdZeeSZyuApu5fsCuPzvyAyKdEbNcmEVEEhgJAW",
                            ),
                            writable_indexes: vec![0, 1, 2, 3, 4, 5],
                            readonly_indexes: vec![],
                        },
                        MessageAddressTableLookup {
                            account_key: Pubkey::from_str_const(
                                "EDDSpjZHrsFKYTMJDcBqXAjkLcu9EKdvrQR4XnqsXErH",
                            ),
                            writable_indexes: vec![0],
                            readonly_indexes: vec![3, 4, 5],
                        },
                    ],
                }),
            },
            meta: original_tx_meta.clone(),
            is_vote: false,
            slot: 123,
            index: Some(0),
            block_time: Some(123),
            block_hash: None,
            bank_id: None,
        };
        let transaction_metadata = transaction_update
            .clone()
            .try_into()
            .expect("transaction metadata");
        let instructions_with_metadata: InstructionsWithMetadata =
            extract_instructions_with_metadata(
                &Arc::new(transaction_metadata),
                &transaction_update,
            )
            .expect("extract instructions with metadata");
        let nested_instructions: NestedInstructions = instructions_with_metadata.into();

        // Assert
        assert_eq!(original_tx_meta, expected_tx_meta);
        assert_eq!(nested_instructions.len(), 4);
        assert_eq!(nested_instructions[0].inner_instructions.len(), 0);
        assert_eq!(nested_instructions[1].inner_instructions.len(), 0);
        assert_eq!(nested_instructions[2].inner_instructions.len(), 0);
        assert_eq!(nested_instructions[3].inner_instructions.len(), 2);
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_keeps_token_balances_without_owner_or_program_id(
    ) {
        let meta: UiTransactionStatusMeta = serde_json::from_value(serde_json::json!({
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "preTokenBalances": [{
                "accountIndex": 8,
                "mint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "uiTokenAmount": {
                    "amount": "20265968972348",
                    "decimals": 6,
                    "uiAmount": 20265968.972348,
                    "uiAmountString": "20265968.972348"
                }
            }],
            "postTokenBalances": [{
                "accountIndex": 1,
                "mint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "owner": "61o5FKQ7h2BFB1SVVBXqtiGy4oAy2wcNuDXoxUdAYWQq",
                "uiTokenAmount": {
                    "amount": "5563807750",
                    "decimals": 6,
                    "uiAmount": 5563.80775,
                    "uiAmountString": "5563.80775"
                }
            }]
        }))
        .expect("deserialize meta");

        let tx_meta = transaction_metadata_from_original_meta(meta)
            .expect("transaction metadata from original meta");

        assert_eq!(
            tx_meta.pre_token_balances,
            Some(vec![TransactionTokenBalance {
                account_index: 8,
                mint: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_owned(),
                ui_token_amount: UiTokenAmount {
                    ui_amount: Some(20265968.972348),
                    decimals: 6,
                    amount: "20265968972348".to_owned(),
                    ui_amount_string: "20265968.972348".to_owned(),
                },
                owner: String::new(),
                program_id: String::new(),
            }])
        );
        assert_eq!(
            tx_meta.post_token_balances,
            Some(vec![TransactionTokenBalance {
                account_index: 1,
                mint: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_owned(),
                ui_token_amount: UiTokenAmount {
                    ui_amount: Some(5563.80775),
                    decimals: 6,
                    amount: "5563807750".to_owned(),
                    ui_amount_string: "5563.80775".to_owned(),
                },
                owner: "61o5FKQ7h2BFB1SVVBXqtiGy4oAy2wcNuDXoxUdAYWQq".to_owned(),
                program_id: String::new(),
            }])
        );
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_decodes_return_data() {
        let meta = |data: &str| -> UiTransactionStatusMeta {
            serde_json::from_value(serde_json::json!({
                "err": null,
                "status": { "Ok": null },
                "fee": 5000,
                "preBalances": [],
                "postBalances": [],
                "returnData": {
                    "programId": "JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4",
                    "data": [data, "base64"]
                }
            }))
            .expect("deserialize meta")
        };

        let tx_meta = transaction_metadata_from_original_meta(meta("lX/yAgAAAAA="))
            .expect("transaction metadata from original meta");

        assert_eq!(
            tx_meta.return_data,
            Some(TransactionReturnData {
                program_id: Pubkey::from_str_const("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4"),
                data: vec![149, 127, 242, 2, 0, 0, 0, 0],
            })
        );
        assert!(transaction_metadata_from_original_meta(meta("not base64")).is_err());
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_rejects_invalid_inner_instruction_data() {
        let meta: UiTransactionStatusMeta = serde_json::from_value(serde_json::json!({
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "innerInstructions": [{
                "index": 0,
                "instructions": [{
                    "programIdIndex": 0,
                    "accounts": [1],
                    "data": "not*valid*base58",
                    "stackHeight": 2
                }]
            }]
        }))
        .expect("deserialize meta");

        assert!(matches!(
            transaction_metadata_from_original_meta(meta),
            Err(Error::Custom(message)) if message.contains("Invalid base58 inner instruction data")
        ));
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_rejects_invalid_loaded_addresses() {
        let meta: UiTransactionStatusMeta = serde_json::from_value(serde_json::json!({
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "loadedAddresses": {
                "writable": ["not-a-valid-pubkey"],
                "readonly": []
            }
        }))
        .expect("deserialize meta");

        assert!(matches!(
            transaction_metadata_from_original_meta(meta),
            Err(Error::Custom(message)) if message.contains("Invalid writable loaded address")
        ));
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_rejects_invalid_return_data_program_id() {
        let meta: UiTransactionStatusMeta = serde_json::from_value(serde_json::json!({
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "returnData": {
                "programId": "not-a-valid-pubkey",
                "data": ["lX/yAgAAAAA=", "base64"]
            }
        }))
        .expect("deserialize meta");

        assert!(matches!(
            transaction_metadata_from_original_meta(meta),
            Err(Error::Custom(message)) if message.contains("Invalid return data program id")
        ));
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_rejects_invalid_token_balance_owner() {
        let meta: UiTransactionStatusMeta = serde_json::from_value(serde_json::json!({
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "preTokenBalances": [{
                "accountIndex": 1,
                "mint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "owner": "not-a-valid-pubkey",
                "uiTokenAmount": {
                    "amount": "1000",
                    "decimals": 6,
                    "uiAmount": 0.001,
                    "uiAmountString": "0.001"
                }
            }]
        }))
        .expect("deserialize meta");

        assert!(matches!(
            transaction_metadata_from_original_meta(meta),
            Err(Error::Custom(message)) if message.contains("Invalid token balance owner")
        ));
    }

    #[test]
    fn test_transaction_metadata_from_original_meta_rejects_invalid_token_balance_program_id() {
        let meta: UiTransactionStatusMeta = serde_json::from_value(serde_json::json!({
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "postTokenBalances": [{
                "accountIndex": 1,
                "mint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "owner": "61o5FKQ7h2BFB1SVVBXqtiGy4oAy2wcNuDXoxUdAYWQq",
                "programId": "not-a-valid-program-id",
                "uiTokenAmount": {
                    "amount": "1000",
                    "decimals": 6,
                    "uiAmount": 0.001,
                    "uiAmountString": "0.001"
                }
            }]
        }))
        .expect("deserialize meta");

        assert!(matches!(
            transaction_metadata_from_original_meta(meta),
            Err(Error::Custom(message)) if message.contains("Invalid token balance program_id")
        ));
    }
}
