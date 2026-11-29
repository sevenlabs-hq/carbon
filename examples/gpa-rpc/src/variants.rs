#![allow(dead_code)]

use {
    carbon_helius_gpa_v2_datasource::{HeliusGpaV2Config, HeliusGpaV2Datasource},
    carbon_rpc_gpa_datasource::GpaDatasource,
    solana_client::{
        rpc_config::RpcProgramAccountsConfig,
        rpc_filter::{Memcmp, RpcFilterType},
    },
    solana_pubkey::Pubkey,
    std::env,
};

const BANK_DISCRIMINATOR: [u8; 8] = [142, 49, 166, 242, 50, 66, 97, 188];

pub fn rpc(program: Pubkey) -> GpaDatasource {
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![RpcFilterType::Memcmp(Memcmp::new_raw_bytes(
            0,
            BANK_DISCRIMINATOR.to_vec(),
        ))]),
        ..RpcProgramAccountsConfig::default()
    };

    GpaDatasource::new_with_config(
        env::var("RPC_URL").expect("RPC_URL must be set"),
        program,
        config,
    )
}

pub fn helius_gpa_v2(program: Pubkey) -> HeliusGpaV2Datasource {
    let config = HeliusGpaV2Config::new(None, None, Some(1000));

    HeliusGpaV2Datasource::new_with_config(
        env::var("HELIUS_RPC_URL").expect("HELIUS_RPC_URL must be set"),
        program,
        config,
    )
}
