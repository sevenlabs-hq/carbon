use carbon_core::instruction::InstructionDecoder;
use carbon_test_utils::{read_account, read_instruction};
use carbon_toro_protocol_decoder::{
    accounts::wrap_vault::WrapVault, instructions::ToroProtocolInstruction, ToroProtocolDecoder,
    PROGRAM_ID,
};

#[test]
fn named_wrap_vault_matches_live_mainnet_bytes() {
    let account = read_account("tests/fixtures/named_wrap_vault.json").expect("account fixture");
    assert_eq!(account.owner, PROGRAM_ID);
    assert_eq!(account.data.len(), 1744);
    let vault = WrapVault::decode(&account.data).expect("WrapVault decode");
    assert_eq!(
        vault.unwrapped_mint.to_string(),
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
    );
    assert_eq!(
        vault.unwrapped_token_program.to_string(),
        "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"
    );
    assert_eq!(
        vault.wrapped_mint.to_string(),
        "FYyD1er1MQAquZBfncbVbUcoQyrcucyMLrpMTQnUwwG4"
    );
    assert_eq!(
        vault.escrow.to_string(),
        "68GF6dQP2hnf2KLPvAZTjKmebbvGSiJBrwhSjjcZLpRH"
    );
    assert_eq!(vault.vault_id, 1);
}

#[test]
fn named_wrap_instruction_decodes_from_mainnet_tx() {
    let ix = read_instruction("tests/fixtures/named_wrap_top0_disc11.json").expect("ix fixture");
    assert_eq!(ix.program_id, PROGRAM_ID);
    assert_eq!(ix.data.first().copied(), Some(11));
    match ToroProtocolDecoder
        .decode_instruction(&ix)
        .expect("wrap decode")
    {
        ToroProtocolInstruction::Wrap { data, accounts, .. } => {
            assert!(data.amount > 0);
            assert_eq!(
                accounts.wrap_vault.to_string(),
                "54gbPDBLWzNP3bjFVfc43cMp4QNUeFVucUkwADDPZsDL"
            );
        }
        other => panic!("expected Wrap, got {other:?}"),
    }
}

#[test]
fn named_route2_instruction_decodes_from_mainnet_tx() {
    let ix = read_instruction("tests/fixtures/named_route2_top0_disc36.json").expect("ix fixture");
    assert_eq!(ix.data.first().copied(), Some(36));
    match ToroProtocolDecoder
        .decode_instruction(&ix)
        .expect("route2 decode")
    {
        ToroProtocolInstruction::SwapLstToLst { data, .. } => {
            assert_eq!(data.amount_in, 1_000_000);
        }
        other => panic!("expected SwapLstToLst, got {other:?}"),
    }
}

#[test]
fn named_decoder_rejects_live_program_id() {
    let mut ix =
        read_instruction("tests/fixtures/named_wrap_top0_disc11.json").expect("ix fixture");
    ix.program_id = "62sN5ruWpmEssLxmfwgvEPpsE9oAcUAhJgtWeDdNahHP"
        .parse()
        .unwrap();
    assert!(ToroProtocolDecoder.decode_instruction(&ix).is_none());
}
