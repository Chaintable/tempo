//! Produce a state-root-verified absence proof from a Tempo database.
use alloy_consensus::BlockHeader;
use alloy_primitives::keccak256;
use clap::Parser;
use eyre::{ensure, eyre};
use reth_chainspec::EthChainSpec;
use reth_cli_commands::common::{AccessRights, EnvironmentArgs};
use reth_ethereum::tasks::Runtime;
use reth_provider::{BlockReader, TransactionVariant, providers::BlockchainProvider};
use reth_storage_api::StateRangeProviderFactory;
use reth_trie_common::{Nibbles, proof::verify_proof};
use tempo_chainspec::spec::{TempoChainSpecParser, TempoHardforks};
use tempo_node::node::TempoNode;

#[derive(Debug, Parser)]
pub struct ProjectionBaseline {
    #[command(flatten)]
    env: EnvironmentArgs<TempoChainSpecParser>,
    /// Canonical pre-T14 height with a retained trie.
    #[arg(long)]
    block: u64,
}

impl ProjectionBaseline {
    pub(crate) async fn execute(self, runtime: Runtime) -> eyre::Result<()> {
        let spec = self.env.chain.clone();
        let env = self.env.init::<TempoNode>(AccessRights::RO, runtime)?;
        let db = BlockchainProvider::new(env.provider_factory)?;
        let block = db
            .recovered_block(self.block.into(), TransactionVariant::NoHash)?
            .ok_or_else(|| eyre!("canonical block {} unavailable", self.block))?;
        ensure!(
            !spec.tempo_hardfork_at(block.timestamp()).is_t14(),
            "baseline must precede T14"
        );
        let root = block.state_root();
        let trie = db
            .state_range_provider(root)?
            .ok_or_else(|| eyre!("trie unavailable for {root}"))?;
        let namespace = keccak256(b"chaintable/tempo/config-commitment/v1");
        if trie
            .account_range(namespace, namespace, 256)?
            .items
            .first()
            .is_some_and(|(key, _)| *key == namespace)
        {
            tracing::error!(chain_id = spec.chain().id(), height = self.block, block_hash = %block.hash(),
                %namespace, projection_version = 1, source = "baseline", "TEMPO_PROJECTION_NAMESPACE_COLLISION");
            eyre::bail!("TEMPO_PROJECTION_NAMESPACE_COLLISION at {namespace}");
        }
        let proof = trie.account_range_proof(&[namespace])?;
        verify_proof(root, Nibbles::unpack(namespace), None, &proof)?;
        println!(
            "{}",
            serde_json::json!({
                "chain_id": spec.chain().id(), "block_number": self.block, "block_hash": block.hash(),
                "state_root": root, "projection_version": 1, "namespace": namespace, "proof": proof,
            })
        );
        Ok(())
    }
}
