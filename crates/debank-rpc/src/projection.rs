use crate::debank_trace::{AccountStorageDiff, BlockStorageDiff, IndexValuePair};
use alloy_primitives::{Address, B256, b256, keccak256};
use evm2::evm::AccountInfo;
use jsonrpsee::types::ErrorObjectOwned;
use reth_rpc_eth_types::EthApiError;
use tempo_chainspec::TempoHardfork;
use tempo_primitives::account::{CONFIGURABLE_ACCOUNT_CODE_HASH, decode_config_commitment};

const NAMESPACE: B256 = b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");
const COLLISION: &str = "TEMPO_PROJECTION_NAMESPACE_COLLISION";

pub(crate) struct Projection {
    namespace: B256,
    chain_id: u64,
    height: u64,
    hash: B256,
}

impl Projection {
    pub(crate) fn new(chain_id: u64, height: u64, hash: B256) -> Self {
        Self {
            namespace: NAMESPACE,
            chain_id,
            height,
            hash,
        }
    }

    fn collision(&self, address: Option<Address>, source: &str) -> EthApiError {
        tracing::error!(target: "debank_rpc", chain_id = self.chain_id, height = self.height,
            block_hash = %self.hash, namespace = %self.namespace, projection_version = 1,
            ?address, source, error_id = COLLISION, "Tempo projection namespace occupied");
        EthApiError::other(ErrorObjectOwned::owned(-32603, COLLISION, Some(COLLISION)))
    }

    pub(crate) fn check(&self, address: Address, source: &str) -> Result<(), EthApiError> {
        if keccak256(address) == self.namespace {
            return Err(self.collision(Some(address), source));
        }
        Ok(())
    }

    pub(crate) fn change(
        &self,
        address: Address,
        before: Option<&AccountInfo>,
        after: Option<&AccountInfo>,
        spec: TempoHardfork,
    ) -> Result<Option<IndexValuePair>, EthApiError> {
        let decode = |info: Option<&AccountInfo>| {
            let Some(info) = info else {
                return Ok(B256::ZERO);
            };
            let hash = decode_config_commitment(&info.extension, spec).map_err(|err| {
                EthApiError::EvmCustom(format!("invalid commitment for {address}: {err}"))
            })?;
            if !hash.is_zero() && info.code_hash != CONFIGURABLE_ACCOUNT_CODE_HASH {
                return Err(EthApiError::EvmCustom(format!(
                    "missing configurable account marker for {address}"
                )));
            }
            Ok(hash)
        };
        let before = decode(before)?;
        let after = decode(after)?;
        if !before.is_zero() && after.is_zero() {
            return Err(EthApiError::EvmCustom(format!(
                "cleared commitment for {address}"
            )));
        }
        Ok((before != after).then(|| IndexValuePair {
            index: keccak256(address),
            value: after.into(),
        }))
    }

    pub(crate) fn append(
        &self,
        diff: &mut BlockStorageDiff,
        mut rows: Vec<IndexValuePair>,
    ) -> Result<(), EthApiError> {
        if diff
            .new_accounts
            .iter()
            .any(|a| a.address == self.namespace)
            || diff.deleted_accounts.contains(&self.namespace)
            || diff
                .storage_diffs
                .iter()
                .any(|a| a.address == self.namespace)
        {
            return Err(self.collision(None, "native_diff"));
        }
        if rows.is_empty() {
            return Ok(());
        }
        rows.sort_unstable_by_key(|row| row.index);
        if rows.windows(2).any(|w| w[0].index == w[1].index) {
            return Err(EthApiError::EvmCustom(
                "duplicate Tempo projection slot".into(),
            ));
        }
        let position = diff
            .storage_diffs
            .partition_point(|group| group.address < self.namespace);
        diff.storage_diffs.insert(
            position,
            AccountStorageDiff {
                address: self.namespace,
                diffs: rows,
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempo_primitives::account::encode_config_commitment;

    #[test]
    fn namespace_and_commitment_wire_keys() {
        let projection = Projection::new(4217, 1, B256::ZERO);
        assert_eq!(
            projection.namespace,
            keccak256(b"chaintable/tempo/config-commitment/v1")
        );
        let address = Address::with_last_byte(1);
        let info = AccountInfo {
            extension: encode_config_commitment(B256::with_last_byte(2)).into(),
            code_hash: CONFIGURABLE_ACCOUNT_CODE_HASH,
            ..Default::default()
        };
        let row = projection
            .change(address, None, Some(&info), TempoHardfork::T14)
            .unwrap()
            .unwrap();
        assert_eq!(
            row.index,
            b256!("1468288056310c82aa4c01a7e12a10f8111a0560e72b700555479031b86c357d")
        );
        assert_eq!(row.value, alloy_primitives::U256::from(2));
        let mut diff = BlockStorageDiff::default();
        projection.append(&mut diff, vec![row]).unwrap();
        assert!(diff.new_accounts.is_empty());
        assert_eq!(diff.storage_diffs[0].address, NAMESPACE);
        assert!(
            projection
                .change(address, Some(&info), Some(&info), TempoHardfork::T14)
                .unwrap()
                .is_none()
        );
        assert!(
            projection
                .change(address, Some(&info), None, TempoHardfork::T14)
                .is_err()
        );
        assert!(
            projection
                .change(address, None, Some(&info), TempoHardfork::T13)
                .is_err()
        );
    }

    #[test]
    fn rejects_invalid_extension_in_parent_or_final_state() {
        let projection = Projection::new(4217, 1, B256::ZERO);
        let address = Address::with_last_byte(1);
        for (bytes, reason) in [
            (vec![1; 33], "unsupported account commitment format"),
            (vec![0; 32], "tagged account commitment must be 33 bytes"),
            (vec![0; 34], "tagged account commitment must be 33 bytes"),
            (vec![0; 33], "explicit zero account commitment"),
        ] {
            let invalid = AccountInfo {
                code_hash: CONFIGURABLE_ACCOUNT_CODE_HASH,
                extension: alloy_primitives::Bytes::from(bytes).into(),
                ..Default::default()
            };
            for (before, after) in [(None, Some(&invalid)), (Some(&invalid), None)] {
                let err = projection
                    .change(address, before, after, TempoHardfork::T14)
                    .unwrap_err();
                assert!(
                    matches!(err, EthApiError::EvmCustom(ref msg) if msg == &format!("invalid commitment for {address}: {reason}")),
                    "{err}"
                );
            }
        }
        let unmarked = AccountInfo {
            extension: encode_config_commitment(B256::with_last_byte(1)).into(),
            ..Default::default()
        };
        let err = projection
            .change(address, None, Some(&unmarked), TempoHardfork::T14)
            .unwrap_err();
        assert!(
            matches!(err, EthApiError::EvmCustom(ref msg) if msg == &format!("missing configurable account marker for {address}"))
        );
    }

    #[test]
    fn nonce_only_change_emits_no_row_and_owner_update_exports_final_value() {
        let projection = Projection::new(4217, 1, B256::ZERO);
        let address = Address::with_last_byte(1);
        for commitment in [B256::ZERO, B256::with_last_byte(7)] {
            let before = AccountInfo {
                code_hash: if commitment.is_zero() {
                    AccountInfo::default().code_hash
                } else {
                    CONFIGURABLE_ACCOUNT_CODE_HASH
                },
                extension: encode_config_commitment(commitment).into(),
                ..Default::default()
            };
            let paid = AccountInfo {
                nonce: before.nonce + 1,
                ..before.clone()
            };
            assert_eq!(
                projection
                    .change(address, Some(&before), Some(&paid), TempoHardfork::T14)
                    .unwrap(),
                None
            );
        }
        let registered = |n| AccountInfo {
            code_hash: CONFIGURABLE_ACCOUNT_CODE_HASH,
            extension: encode_config_commitment(B256::with_last_byte(n)).into(),
            ..Default::default()
        };
        let row = projection
            .change(
                address,
                Some(&registered(7)),
                Some(&registered(9)),
                TempoHardfork::T14,
            )
            .unwrap()
            .unwrap();
        assert_eq!(row.value, alloy_primitives::U256::from(9));
    }

    #[test]
    fn append_preserves_native_groups_and_orders_projection_slots() {
        let projection = Projection::new(4217, 1, B256::ZERO);
        let row = |i| IndexValuePair {
            index: B256::with_last_byte(i),
            value: alloy_primitives::U256::from(i),
        };
        let group = |address| AccountStorageDiff {
            address,
            diffs: vec![row(8)],
        };
        let mut diff = BlockStorageDiff {
            storage_diffs: vec![group(B256::ZERO), group(B256::repeat_byte(0xff))],
            ..Default::default()
        };
        let native = diff.clone();
        let err = projection
            .append(&mut diff, vec![row(3), row(1), row(3)])
            .unwrap_err();
        assert!(
            matches!(err, EthApiError::EvmCustom(ref msg) if msg == "duplicate Tempo projection slot")
        );
        assert_eq!(diff, native);
        projection.append(&mut diff, vec![row(3), row(1)]).unwrap();
        assert_eq!(
            diff.storage_diffs.remove(1),
            AccountStorageDiff {
                address: NAMESPACE,
                diffs: vec![row(1), row(3)]
            }
        );
        assert_eq!(diff, native);
    }

    #[test]
    fn native_account_or_storage_collision_rejects_the_entire_diff() {
        let projection = Projection::new(4217, 1, B256::ZERO);
        for native in [
            BlockStorageDiff {
                new_accounts: vec![crate::debank_trace::NewAccount {
                    address: NAMESPACE,
                    balance: alloy_primitives::U256::from(1),
                    nonce: 0,
                    code_hash: B256::ZERO,
                }],
                ..Default::default()
            },
            BlockStorageDiff {
                deleted_accounts: vec![NAMESPACE],
                ..Default::default()
            },
            BlockStorageDiff {
                storage_diffs: vec![AccountStorageDiff {
                    address: NAMESPACE,
                    diffs: vec![IndexValuePair {
                        index: B256::with_last_byte(99),
                        value: alloy_primitives::U256::from(1),
                    }],
                }],
                ..Default::default()
            },
        ] {
            for rows in [
                vec![],
                vec![IndexValuePair {
                    index: B256::with_last_byte(1),
                    value: alloy_primitives::U256::from(2),
                }],
            ] {
                let mut diff = native.clone();
                let err: ErrorObjectOwned = projection.append(&mut diff, rows).unwrap_err().into();
                assert_eq!(err.code(), -32603);
                assert_eq!(
                    serde_json::from_str::<String>(err.data().unwrap().get()).unwrap(),
                    COLLISION
                );
                assert_eq!(diff, native);
            }
        }
    }

    #[test]
    fn collision_survives_rpc_conversion_without_any_projection_rows() {
        let address = Address::with_last_byte(1);
        let projection = Projection {
            namespace: keccak256(address),
            ..Projection::new(4217, 1, B256::ZERO)
        };
        let err: ErrorObjectOwned = projection.check(address, "replay").unwrap_err().into();
        assert_eq!(
            serde_json::from_str::<String>(err.data().unwrap().get()).unwrap(),
            COLLISION
        );
        let mut diff = BlockStorageDiff {
            deleted_accounts: vec![projection.namespace],
            ..Default::default()
        };
        assert!(projection.append(&mut diff, vec![]).is_err());
    }
}
