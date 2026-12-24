use carbon_core::instruction::InstructionDecoder;
use carbon_test_utils::{read_account, read_instruction};
use carbon_toro_protocol_live_decoder::{
    accounts::{managed_pair::ManagedPair, wrap_vault::WrapVault},
    instructions::ToroProtocolLiveInstruction,
    ToroProtocolLiveDecoder, PROGRAM_ID,
};

#[test]
fn live_wrap_vault_matches_live_mainnet_bytes() {
    let account = read_account("tests/fixtures/live_wrap_vault.json").expect("account fixture");
    assert_eq!(account.owner, PROGRAM_ID);
    assert_eq!(account.data.len(), 1744);
    let vault = WrapVault::decode(&account.data).expect("WrapVault decode");
    assert_eq!(
        vault.unwrapped_mint.to_string(),
        "So11111111111111111111111111111111111111112"
    );
    assert_eq!(
        vault.wrapped_mint.to_string(),
        "GD3zCihwACgDj8fSJKw5nPgPRhgbbscVNtmaW4BThECT"
    );
    assert_eq!(
        vault.escrow.to_string(),
        "Gdj1extNe2nypTa7EHh1QJQWbWe6w7ahUU5oZWR5d5vQ"
    );
    assert_eq!(vault.vault_id, 836522938);
}

#[test]
fn live_created_wrap_vault_matches_create_instruction() {
    let account =
        read_account("tests/fixtures/live_wrap_vault_ce2.json").expect("created vault fixture");
    assert_eq!(account.owner, PROGRAM_ID);
    assert_eq!(account.data.len(), 1744);
    let vault = WrapVault::decode(&account.data).expect("created WrapVault decode");
    assert_eq!(
        vault.unwrapped_mint.to_string(),
        "Gmd2K22WVRjhMH7eFfAWNa2y782zKSgHcgd8Gd457Mzt"
    );
    assert_eq!(
        vault.wrapped_mint.to_string(),
        "8sWLmrh7YcN2dQMk9T9zH6HrP6eCdTzEVa9qiTkEvCEd"
    );
    assert_eq!(
        vault.escrow.to_string(),
        "HB7RVaatmtTagAxHE2D57qVu15x2saZp2ui55pba2ARP"
    );
    assert_eq!(vault.vault_id, 225543686);
}

#[test]
fn live_managed_pair_matches_live_mainnet_bytes() {
    let account = read_account("tests/fixtures/live_managed_pair.json").expect("account fixture");
    assert_eq!(account.owner, PROGRAM_ID);
    assert_eq!(account.data.len(), 1984);
    let pair = ManagedPair::decode(&account.data).expect("ManagedPair decode");
    assert_eq!(
        pair.asset_mint.to_string(),
        "8sWLmrh7YcN2dQMk9T9zH6HrP6eCdTzEVa9qiTkEvCEd"
    );
    assert_eq!(
        pair.torosol_mint.to_string(),
        "Gmd2K22WVRjhMH7eFfAWNa2y782zKSgHcgd8Gd457Mzt"
    );
    assert_eq!(
        pair.whirlpool.to_string(),
        "AEf8wNKrEWSssfRTeGqWyfd8fNUcvjKSmX4xfB6nyMiu"
    );
}

#[test]
fn live_wrap_transaction_instructions_decode() {
    let create = read_instruction("tests/fixtures/live_wrap_top2_disc10.json").expect("create ix");
    let init = read_instruction("tests/fixtures/live_wrap_top3_disc19.json").expect("init ix");
    let wrap = read_instruction("tests/fixtures/live_wrap_top5_disc11.json").expect("wrap ix");

    match ToroProtocolLiveDecoder
        .decode_instruction(&create)
        .expect("create decode")
    {
        ToroProtocolLiveInstruction::CreateWrappedMint { data, accounts, .. } => {
            assert_eq!(data.vault_id, 225543686);
            assert_eq!(
                accounts.wrap_vault.to_string(),
                "Ce2yYJYfMh6kTMotXEmiys8U8Sg33qWk7yAUnU5anbhE"
            );
        }
        other => panic!("expected CreateWrappedMint, got {other:?}"),
    }
    match ToroProtocolLiveDecoder
        .decode_instruction(&init)
        .expect("init decode")
    {
        ToroProtocolLiveInstruction::InitWrapActorRef { .. } => {}
        other => panic!("expected InitWrapActorRef, got {other:?}"),
    }
    match ToroProtocolLiveDecoder
        .decode_instruction(&wrap)
        .expect("wrap decode")
    {
        ToroProtocolLiveInstruction::Wrap { data, accounts, .. } => {
            assert!(data.amount > 0);
            assert_eq!(data.amount, 4_950_000);
            assert_eq!(
                accounts.wrap_vault.to_string(),
                "Ce2yYJYfMh6kTMotXEmiys8U8Sg33qWk7yAUnU5anbhE"
            );
        }
        other => panic!("expected Wrap, got {other:?}"),
    }
}

#[test]
fn live_decoder_rejects_named_program_id() {
    let mut ix = read_instruction("tests/fixtures/live_wrap_top5_disc11.json").expect("ix fixture");
    ix.program_id = "toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG"
        .parse()
        .unwrap();
    assert!(ToroProtocolLiveDecoder.decode_instruction(&ix).is_none());
}
