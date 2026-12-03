//! DeBank block trace types and trace building functions.
//!
//! Ported from reth-x `crates/rpc/rpc-eth-types/src/debank.rs` with Tempo adaptations.

use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::{
    Address, B256 as H256, BlockHash, BlockNumber, Bytes, Log, U256, hex, keccak256,
};
use alloy_rlp::{RlpDecodable, RlpEncodable};
use alloy_rpc_types_eth::Header;
use evm2::evm::Database;
use evm2_inspectors::tracing::{
    CallTraceArena,
    types::{CallKind, CallLog, CallTraceNode, TraceMemberOrder},
};
use reth_db_api::models::{AccountBeforeTx, BlockNumberAddress};
use reth_evm::BundleState;
use reth_primitives_traits::StorageEntry;
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    str::FromStr,
};

// ---------------------------------------------------------------------------
// State diff types (RLP-encoded for S3 storage)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, RlpDecodable, RlpEncodable, Default)]
pub struct BlockStorageDiff {
    pub hash: H256,
    pub parent_hash: H256,
    pub new_accounts: Vec<NewAccount>,
    pub deleted_accounts: Vec<H256>,
    pub storage_diffs: Vec<AccountStorageDiff>,
    pub new_codes: Vec<NewCode>,
}

#[derive(Debug, Clone, PartialEq, RlpDecodable, RlpEncodable)]
pub struct NewAccount {
    pub address: H256,
    pub balance: U256,
    pub nonce: u64,
    pub code_hash: H256,
}

#[derive(Debug, Clone, PartialEq, RlpDecodable, RlpEncodable)]
pub struct AccountStorageDiff {
    pub address: H256,
    pub diffs: Vec<IndexValuePair>,
}

#[derive(Debug, Clone, PartialEq, RlpDecodable, RlpEncodable)]
pub struct IndexValuePair {
    pub index: H256,
    pub value: U256,
}

#[derive(Debug, Clone, PartialEq, RlpDecodable, RlpEncodable)]
pub struct NewCode {
    pub code_hash: H256,
    pub code: Bytes,
}

// ---------------------------------------------------------------------------
// BlockFile types (JSON for S3 / background-tracer)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[serde(default)]
pub struct DebankBlock {
    pub id: BlockHash,
    pub height: BlockNumber,
    pub parent_id: BlockHash,
    pub base_fee_per_gas: Option<u64>,
    pub miner: Address,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub timestamp: u64,
    pub process_start_timestamp: u128,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[serde(default)]
pub struct DebankTransaction {
    pub id: String,
    #[serde(rename = "from_addr")]
    pub from: Address,
    #[serde(rename = "to_addr")]
    pub to: Address,
    pub gas_limit: u64,
    pub gas_price: u128,
    pub gas_used: u64,
    pub status: bool,
    #[serde(rename = "max_fee_per_gas")]
    pub gas_fee_cap: u128,
    #[serde(rename = "max_priority_fee_per_gas")]
    pub gas_tip_cap: u128,
    pub input: Bytes,
    pub nonce: u64,
    #[serde(rename = "idx")]
    pub transaction_index: u64,
    pub value: U256,
    // Tempo 0x76 (AA tx) fields — None/empty for standard tx types.
    // Aligned with TempoTransaction in crates/primitives/src/transaction/tempo_transaction.rs
    /// Chain ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain_id: Option<u64>,
    /// All calls in the AA tx. Standard txs have a single call derived from to/value/input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls: Option<Vec<TempoCall>>,
    /// TIP-20 token address used to pay gas fees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_token: Option<Address>,
    /// 2D nonce key for parallelizable transactions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nonce_key: Option<U256>,
    /// Transaction validity window (unix timestamp upper bound).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_before: Option<u64>,
    /// Transaction validity window (unix timestamp lower bound).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_after: Option<u64>,
    /// Signature type: "secp256k1", "p256", or "webAuthn".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature_type: Option<String>,
    /// Full signature object (format varies by signature_type).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<serde_json::Value>,
    /// Fee payer signature for gas sponsorship.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_payer_signature: Option<serde_json::Value>,
    /// Key authorization data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_authorization: Option<serde_json::Value>,
    /// AA authorization list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aa_authorization_list: Option<Vec<serde_json::Value>>,
    /// EIP-2930 access list (also used by 0x76 AA tx).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_list: Option<Vec<serde_json::Value>>,
}

/// A single call within a Tempo AA transaction.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TempoCall {
    /// `None` (serialized as `null`) for a CREATE call, matching Tempo's `TxKind`.
    pub to: Option<Address>,
    pub value: U256,
    pub input: Bytes,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DebankEvent {
    pub id: String,
    pub contract_id: Address,
    pub selector: String,
    pub topics: Vec<String>,
    pub data: Bytes,
    pub parent_trace_id: String,
    pub pos_in_parent_trace: usize,
    pub idx: usize,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DebankTrace {
    pub id: String,
    pub from_addr: Address,
    pub gas_limit: u64,
    pub input: Bytes,
    pub to_addr: Address,
    pub value: U256,
    pub gas_used: u64,
    pub output: Bytes,
    #[serde(rename = "type")]
    pub call_create_type: String,
    pub call_type: String,
    pub tx_id: String,
    pub parent_trace_id: String,
    pub pos_in_parent_trace: usize,
    pub self_storage_change: bool,
    pub storage_change: bool,
    pub subtraces: usize,
    pub trace_address: Vec<usize>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct BlockValidation {
    pub validation_hash: i64,
    pub is_fork: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[serde(default)]
pub struct BlockFile {
    pub block: DebankBlock,
    #[serde(rename = "txs")]
    pub transactions: Vec<DebankTransaction>,
    pub events: Vec<DebankEvent>,
    pub traces: Vec<DebankTrace>,
    pub error_events: Vec<DebankEvent>,
    pub error_traces: Vec<DebankTrace>,
    pub storage_contracts: Vec<Address>,
}

impl BlockFile {
    pub fn validation(&self) -> BlockValidation {
        let mut ids = Vec::new();
        ids.push(self.block.id.to_string());
        for transaction in &self.transactions {
            ids.push(transaction.id.to_string());
        }
        for event in &self.events {
            ids.push(event.id.clone());
        }
        for trace in &self.traces {
            ids.push(trace.id.clone());
        }
        BlockValidation {
            validation_hash: calc_validation_hash(&ids),
            is_fork: false,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct DebankOutPut {
    pub block_file: BlockFile,
    pub header: Header,
    pub state_diff: Bytes,
    pub validation_hash: i64,
}

// ---------------------------------------------------------------------------
// ID calculation
// ---------------------------------------------------------------------------

pub trait DebankID {
    fn debank_id(&self) -> String;

    fn calculate_id(args: Vec<&str>) -> String {
        use md5::{Digest, Md5};
        let mut hasher = Md5::new();
        for arg in args {
            hasher.update(arg.as_bytes());
        }
        let result = hasher.finalize();
        format!("{result:x}")
    }
}

impl DebankID for DebankEvent {
    fn debank_id(&self) -> String {
        Self::calculate_id(vec![
            &self.parent_trace_id,
            &self.pos_in_parent_trace.to_string(),
        ])
    }
}

impl DebankID for DebankTrace {
    fn debank_id(&self) -> String {
        Self::calculate_id(vec![
            &self.tx_id,
            &self.parent_trace_id,
            &self.pos_in_parent_trace.to_string(),
        ])
    }
}

pub fn calc_validation_hash(ids: &[String]) -> i64 {
    let mut sha1_sum = U256::from(0);
    for each in ids {
        let mut hasher = Sha1::new();
        hasher.update(each.as_bytes());
        let hash_int = U256::from_str_radix(&hex::encode(hasher.finalize()), 16)
            .unwrap_or_else(|_| panic!("Failed to convert id {each} to U256"));
        sha1_sum += hash_int;
    }
    let sha1_sum_str = sha1_sum.to_string();
    let last_6_digits = if sha1_sum_str.len() >= 6 {
        &sha1_sum_str[sha1_sum_str.len().saturating_sub(6)..]
    } else {
        &sha1_sum_str
    };
    i64::from_str(last_6_digits).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Error message formatting
// ---------------------------------------------------------------------------

pub(crate) fn fmt_error_msg(res: evm2::interpreter::InstrStop) -> Option<String> {
    use evm2::interpreter::InstrStop as InstructionResult;
    if res.is_success() {
        return None;
    }
    let msg = match res {
        InstructionResult::Revert => "Reverted".to_string(),
        InstructionResult::OutOfGas
        | InstructionResult::PrecompileOOG
        | InstructionResult::MemoryOOG
        | InstructionResult::MemoryLimitOOG
        | InstructionResult::InvalidOperandOOG
        | InstructionResult::ReentrancySentryOOG => "Out of gas".to_string(),
        InstructionResult::OutOfFunds => "Insufficient balance for transfer".to_string(),
        InstructionResult::OpcodeNotFound | InstructionResult::InvalidFEOpcode => {
            "Bad instruction".to_string()
        }
        InstructionResult::StackOverflow => "Out of stack".to_string(),
        InstructionResult::InvalidJump => "Bad jump destination".to_string(),
        InstructionResult::PrecompileError => "Built-in failed".to_string(),
        status => format!("{status:?}"),
    };
    Some(msg)
}

// ---------------------------------------------------------------------------
// Trace node conversion: CallTraceNode → DebankTrace
// ---------------------------------------------------------------------------

impl From<&CallTraceNode> for DebankTrace {
    fn from(call_trace: &CallTraceNode) -> Self {
        let trace = &call_trace.trace;
        let (call_create_type, call_type) = debank_call_types(trace.kind);
        let error = trace.status.and_then(fmt_error_msg);
        let mut debank_trace = Self {
            from_addr: trace.caller,
            gas_limit: trace.gas_limit,
            input: trace.data.clone(),
            to_addr: trace.address,
            value: trace.value,
            gas_used: trace.gas_used,
            output: trace.output.clone(),
            call_create_type: call_create_type.to_string(),
            call_type: call_type.to_string(),
            subtraces: call_trace.children.len(),
            error: error.unwrap_or_default(),
            ..Default::default()
        };
        for op in &trace.steps {
            if op.op == evm2::interpreter::opcode::OpCode::SSTORE {
                debank_trace.self_storage_change = true;
                debank_trace.storage_change = true;
                break;
            }
        }
        debank_trace
    }
}

fn debank_call_types(kind: CallKind) -> (&'static str, &'static str) {
    match kind {
        CallKind::Call => ("call", "call"),
        CallKind::StaticCall => ("call", "staticcall"),
        CallKind::CallCode => ("call", "callcode"),
        CallKind::DelegateCall => ("call", "delegatecall"),
        CallKind::AuthCall => ("call", "authcall"),
        CallKind::Create | CallKind::Create2 => ("create", ""),
    }
}

impl From<&CallLog> for DebankEvent {
    fn from(log: &CallLog) -> Self {
        let selector = log
            .raw_log
            .topics()
            .first()
            .map(|h| h.to_string())
            .unwrap_or_default();
        let topics = log
            .raw_log
            .topics()
            .iter()
            .skip(1)
            .map(|h| h.to_string())
            .collect();
        Self {
            contract_id: log.address,
            selector,
            topics,
            data: log.raw_log.data.clone(),
            ..Default::default()
        }
    }
}

impl From<&Log> for DebankEvent {
    fn from(log: &Log) -> Self {
        let selector = log
            .topics()
            .first()
            .map(|h| h.to_string())
            .unwrap_or_default();
        let topics = if log.topics().len() > 1 {
            log.topics()[1..].iter().map(|h| h.to_string()).collect()
        } else {
            vec![]
        };
        Self {
            contract_id: log.address,
            selector,
            topics,
            data: log.data.data.clone(),
            ..Default::default()
        }
    }
}

// ---------------------------------------------------------------------------
// Trace tree building
// ---------------------------------------------------------------------------

// Trace 节点比 Event 大 ~376 vs ~168 bytes; 整树只在一笔 tx 内构建后即消费，
// 不进入持久存储，不 Box 以避免热路径上的一次 heap 分配。
#[allow(clippy::large_enum_variant)]
enum DebankTraceOrLog {
    Trace(DebankTraceNode),
    Log(DebankEvent),
}

struct DebankTraceNode {
    trace: DebankTrace,
    children: Vec<DebankTraceOrLog>,
    success: bool,
}

const PARENT_CALL_FAILED_ERROR: &str = "parent call failed";

/// Storage writes made by native precompile code inside one call frame, which executes no SSTORE
/// opcode for [`CallTraceArena`] steps to record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeStorageWrites {
    /// The frame wrote its own storage; sets `self_storage_change`.
    pub own: bool,
    /// The frame wrote the storage of any account; sets `storage_change`.
    pub any: bool,
}

#[allow(clippy::too_many_arguments)]
fn build_trace_node(
    tx_id: String,
    parent_trace_id: String,
    pos_in_parent_trace: usize,
    node: &CallTraceNode,
    nodes: &[CallTraceNode],
    native_storage_changes: &[(Address, NativeStorageWrites)],
    parent_success: bool,
    trace_address: Vec<usize>,
    log_index: &mut usize,
) -> DebankTraceNode {
    let mut trace: DebankTrace = node.into();
    if !parent_success && trace.error.is_empty() {
        trace.error = PARENT_CALL_FAILED_ERROR.to_string();
    }
    let mut debank_node = DebankTraceNode {
        trace,
        children: Vec::new(),
        success: node.trace.success && parent_success,
    };
    if let Some((address, writes)) = native_storage_changes.get(node.idx)
        && *address == node.trace.address
    {
        debank_node.trace.self_storage_change |= writes.own;
        debank_node.trace.storage_change |= writes.any;
    }
    debank_node.trace.trace_address = trace_address.clone();
    debank_node.trace.parent_trace_id = parent_trace_id;
    debank_node.trace.pos_in_parent_trace = pos_in_parent_trace;
    debank_node.trace.tx_id = tx_id.clone();
    debank_node.trace.id = debank_node.trace.debank_id();

    let id = debank_node.trace.id.clone();
    let mut child_trace_address = Vec::new();
    for pos in &node.ordering {
        match pos {
            TraceMemberOrder::Call(i) => {
                let child_node = &nodes[node.children[*i]];
                let mut ta = trace_address.clone();
                ta.push(*i);
                child_trace_address = ta.clone();
                let child_trace = build_trace_node(
                    tx_id.clone(),
                    id.clone(),
                    debank_node.children.len(),
                    child_node,
                    nodes,
                    native_storage_changes,
                    parent_success && debank_node.success,
                    ta,
                    log_index,
                );
                if child_trace.trace.storage_change && child_node.trace.success {
                    debank_node.trace.storage_change = true;
                }
                debank_node
                    .children
                    .push(DebankTraceOrLog::Trace(child_trace));
            }
            TraceMemberOrder::Log(i) => {
                let mut child_event: DebankEvent = (&node.logs[*i]).into();
                child_event.pos_in_parent_trace = debank_node.children.len();
                child_event.parent_trace_id = id.clone();
                child_event.id = child_event.debank_id();
                child_event.idx = *log_index;
                // Always increment log_index regardless of trace success,
                // because final success/error classification is based on
                // receipt status (not CallTraceArena success). See trace_block.rs.
                *log_index += 1;
                debank_node
                    .children
                    .push(DebankTraceOrLog::Log(child_event));
            }
            _ => {}
        }
    }
    // selfdestruct handling
    if node.is_selfdestruct() {
        // Build trace_address for selfdestruct: parent's trace_address + next child index.
        // child_trace_address tracks the last child call's address, but if there are no
        // child calls it stays empty. Fall back to parent trace_address + child count.
        let selfdestruct_ta = if child_trace_address.is_empty() {
            let mut ta = trace_address;
            ta.push(node.children.len());
            ta
        } else {
            if let Some(last) = child_trace_address.last_mut() {
                *last += 1;
            }
            child_trace_address
        };
        debank_node.trace.subtraces += 1;
        let mut selfdestruct_trace = DebankTrace {
            from_addr: node.trace.selfdestruct_address().unwrap_or_default(),
            to_addr: node.trace.selfdestruct_refund_target().unwrap_or_default(),
            value: node
                .trace
                .selfdestruct_transferred_value()
                .unwrap_or_default(),
            trace_address: selfdestruct_ta,
            parent_trace_id: id,
            pos_in_parent_trace: debank_node.children.len(),
            tx_id,
            call_create_type: "suicide".to_string(),
            ..Default::default()
        };
        if !debank_node.success {
            selfdestruct_trace.error = PARENT_CALL_FAILED_ERROR.to_string();
        }
        selfdestruct_trace.id = selfdestruct_trace.debank_id();
        debank_node
            .children
            .push(DebankTraceOrLog::Trace(DebankTraceNode {
                trace: selfdestruct_trace,
                children: vec![],
                success: parent_success && debank_node.success,
            }));
    }
    debank_node
}

fn finish_build_traces(
    node: &mut DebankTraceNode,
    traces: &mut Vec<DebankTrace>,
    error_traces: &mut Vec<DebankTrace>,
    events: &mut Vec<DebankEvent>,
    error_events: &mut Vec<DebankEvent>,
) {
    if node.success {
        traces.push(node.trace.clone());
    } else {
        error_traces.push(node.trace.clone());
    }
    for child in &mut node.children {
        match child {
            DebankTraceOrLog::Trace(trace) => {
                trace.trace.parent_trace_id = node.trace.id.clone();
                finish_build_traces(trace, traces, error_traces, events, error_events);
            }
            DebankTraceOrLog::Log(log) => {
                if node.success {
                    events.push(log.clone());
                } else {
                    error_events.push(log.clone());
                }
            }
        }
    }
}

/// Build DeBank traces and events from an EVM2 `CallTraceArena`.
///
/// Returns `(traces, error_traces, events, error_events)`.
pub fn build_debank_traces(
    tx_id: H256,
    traces: CallTraceArena,
    native_storage_changes: &[(Address, NativeStorageWrites)],
    log_index: &std::cell::RefCell<usize>,
) -> (
    Vec<DebankTrace>,
    Vec<DebankTrace>,
    Vec<DebankEvent>,
    Vec<DebankEvent>,
) {
    let nodes = traces.into_nodes();
    if nodes.is_empty() {
        return (vec![], vec![], vec![], vec![]);
    }
    debug_assert_eq!(nodes.len(), native_storage_changes.len());
    debug_assert!(
        nodes
            .iter()
            .zip(native_storage_changes)
            .all(|(node, (address, _))| node.trace.address == *address)
    );
    let mut top = build_trace_node(
        tx_id.to_string(),
        String::new(),
        0,
        &nodes[0],
        &nodes,
        native_storage_changes,
        true,
        vec![],
        &mut log_index.borrow_mut(),
    );
    let mut traces = vec![];
    let mut error_traces = vec![];
    let mut events = vec![];
    let mut error_events = vec![];
    finish_build_traces(
        &mut top,
        &mut traces,
        &mut error_traces,
        &mut events,
        &mut error_events,
    );
    (traces, error_traces, events, error_events)
}

// ---------------------------------------------------------------------------
// State diff extraction from post-execution bundle
// ---------------------------------------------------------------------------

pub fn get_storage_contracts_from_bundle(bundle: &BundleState) -> Vec<Address> {
    let mut addresses = bundle
        .state
        .iter()
        .filter(|(_, account)| !account.storage.is_empty())
        .map(|(address, _)| *address)
        .collect::<Vec<_>>();
    addresses.sort_unstable();
    addresses
}

fn sort_block_storage_diff(diff: &mut BlockStorageDiff) {
    diff.new_accounts
        .sort_unstable_by_key(|account| account.address);
    diff.deleted_accounts.sort_unstable();
    for account in &mut diff.storage_diffs {
        account.diffs.sort_unstable_by_key(|slot| slot.index);
    }
    diff.storage_diffs
        .sort_unstable_by_key(|account| account.address);
    diff.new_codes.sort_unstable_by_key(|code| code.code_hash);
}

pub fn get_storage_diffs_from_bundle<DB: Database>(
    bundle: BundleState,
    pre_db: &mut DB,
) -> BlockStorageDiff {
    let mut new_accounts = Vec::new();
    let mut deleted_accounts = Vec::new();
    let mut storage_diffs = Vec::new();
    let mut new_codes = Vec::new();
    let mut seen_new_code_hashes = HashSet::new();

    for (address, account) in bundle.state {
        let was_destroyed = account.was_destroyed();
        let had_parent_account = account.original_info.is_some();
        let storage_was_wiped = was_destroyed && had_parent_account;
        if was_destroyed && had_parent_account {
            // The state-diff format represents a storage-wide wipe through `deleted_accounts`.
            // A contract destroyed and recreated in the same block therefore needs both the
            // deletion marker and its final account/storage values.
            deleted_accounts.push(keccak256(address.0));
        }

        let Some(info) = account.info else {
            if had_parent_account && !was_destroyed {
                deleted_accounts.push(keccak256(address.0));
            }
            continue;
        };

        let diffs = account
            .storage
            .into_iter()
            .filter(|(_, slot)| {
                if storage_was_wiped {
                    !slot.present_value().is_zero()
                } else {
                    slot.present_value() != slot.original_value()
                }
            })
            .map(|(key, slot)| IndexValuePair {
                index: keccak256::<[u8; 32]>(key.to_be_bytes()),
                value: slot.present_value(),
            })
            .collect::<Vec<_>>();
        let has_storage_changes = !diffs.is_empty();
        if has_storage_changes {
            storage_diffs.push(AccountStorageDiff {
                address: keccak256(address.0),
                diffs,
            });
        }

        let account_changed = account.original_info.as_ref().is_none_or(|original| {
            original.balance != info.balance
                || original.nonce != info.nonce
                || original.code_hash != info.code_hash
        });
        if account_changed || has_storage_changes || (was_destroyed && had_parent_account) {
            new_accounts.push(NewAccount {
                address: keccak256(address.0),
                balance: info.balance,
                nonce: info.nonce,
                code_hash: info.code_hash,
            });
        }

        if let Some(code) = info
            .code
            .as_ref()
            .or_else(|| bundle.contracts.get(&info.code_hash))
        {
            let code_hash = info.code_hash;
            if code_hash == KECCAK_EMPTY {
                continue;
            }
            if let Ok(Some(account)) = pre_db.get_account(&address)
                && account.code_hash == code_hash
            {
                continue;
            }
            if !seen_new_code_hashes.insert(code_hash) {
                continue;
            }
            new_codes.push(NewCode {
                code_hash,
                code: code.original_bytes(),
            });
        }
    }

    let mut diff = BlockStorageDiff {
        hash: H256::ZERO,
        parent_hash: H256::ZERO,
        new_accounts,
        deleted_accounts,
        storage_diffs,
        new_codes,
    };
    sort_block_storage_diff(&mut diff);
    diff
}

pub fn get_storage_diffs_from_changesets<DB: Database>(
    account_changesets: Vec<AccountBeforeTx>,
    storage_changesets: Vec<(BlockNumberAddress, StorageEntry)>,
    destroyed_addresses: &HashSet<Address>,
    mut post_db: DB,
) -> Result<BlockStorageDiff, DB::Error> {
    let mut new_accounts = Vec::new();
    let mut deleted_accounts = BTreeSet::new();
    let mut storage_diffs = Vec::new();
    let mut new_codes = Vec::new();
    let mut changed_code_hashes = BTreeSet::new();
    let mut account_pre_state = BTreeMap::new();
    let mut changed_addresses = BTreeSet::new();

    for account in account_changesets {
        changed_addresses.insert(account.address);
        account_pre_state.insert(account.address, account.info.map(Into::into));
    }

    let mut storage_by_address: BTreeMap<Address, Vec<IndexValuePair>> = BTreeMap::new();
    for (block_address, entry) in storage_changesets {
        let address = block_address.address();
        let final_value = post_db.get_storage(&address, &U256::from_be_bytes(entry.key.0))?;
        let storage_was_wiped = destroyed_addresses.contains(&address);
        if (storage_was_wiped && !final_value.is_zero())
            || (!storage_was_wiped && final_value != entry.value)
        {
            changed_addresses.insert(address);
            storage_by_address
                .entry(address)
                .or_default()
                .push(IndexValuePair {
                    index: keccak256::<[u8; 32]>(entry.key.0),
                    value: final_value,
                });
        }
    }

    changed_addresses.extend(destroyed_addresses);
    for address in changed_addresses {
        let post_account = post_db.get_account(&address)?;
        let pre_account = account_pre_state
            .get(&address)
            .cloned()
            .unwrap_or_else(|| post_account.clone());
        let was_destroyed = destroyed_addresses.contains(&address) && pre_account.is_some();
        if was_destroyed {
            deleted_accounts.insert(keccak256(address.0));
        }

        let diffs = storage_by_address.remove(&address).unwrap_or_default();
        let has_storage_changes = !diffs.is_empty();
        if has_storage_changes {
            storage_diffs.push(AccountStorageDiff {
                address: keccak256(address.0),
                diffs,
            });
        }

        let Some(info) = post_account else {
            if pre_account.is_some() {
                deleted_accounts.insert(keccak256(address.0));
            }
            continue;
        };

        let account_changed = pre_account.as_ref().is_none_or(|original| {
            original.balance != info.balance
                || original.nonce != info.nonce
                || original.code_hash != info.code_hash
        });
        if account_changed || has_storage_changes || was_destroyed {
            if pre_account.as_ref().map(|account| account.code_hash) != Some(info.code_hash) {
                changed_code_hashes.insert(info.code_hash);
            }
            new_accounts.push(NewAccount {
                address: keccak256(address.0),
                balance: info.balance,
                nonce: info.nonce,
                code_hash: info.code_hash,
            });
        }
    }

    for code_hash in changed_code_hashes {
        if code_hash != KECCAK_EMPTY {
            let code = post_db.get_code_by_hash(&code_hash)?;
            new_codes.push(NewCode {
                code_hash,
                code: code.original_bytes(),
            });
        }
    }

    let mut diff = BlockStorageDiff {
        hash: H256::ZERO,
        parent_hash: H256::ZERO,
        new_accounts,
        deleted_accounts: deleted_accounts.into_iter().collect(),
        storage_diffs,
        new_codes,
    };
    sort_block_storage_diff(&mut diff);
    Ok(diff)
}

// ---------------------------------------------------------------------------
// Genesis block helpers
// ---------------------------------------------------------------------------

pub fn get_storage_contracts_from_genesis(genesis: &alloy_genesis::Genesis) -> Vec<Address> {
    let mut storage_contracts = genesis
        .alloc
        .iter()
        .filter(|(_, account)| account.storage.is_some())
        .map(|(address, _)| *address)
        .collect::<Vec<_>>();
    storage_contracts.sort_unstable();
    storage_contracts
}

impl From<&alloy_genesis::Genesis> for BlockStorageDiff {
    fn from(genesis: &alloy_genesis::Genesis) -> Self {
        let mut new_accounts = Vec::new();
        let mut new_codes = Vec::new();
        let mut storage_diffs = Vec::new();

        for (address, account) in &genesis.alloc {
            let code_hash = if let Some(code) = &account.code {
                let code_hash = keccak256(code);
                new_codes.push(NewCode {
                    code_hash,
                    code: code.clone(),
                });
                code_hash
            } else {
                KECCAK_EMPTY
            };

            new_accounts.push(NewAccount {
                address: keccak256(address.0),
                balance: account.balance,
                nonce: account.nonce.unwrap_or_default(),
                code_hash,
            });

            if let Some(storage) = &account.storage {
                let diffs: Vec<IndexValuePair> = storage
                    .iter()
                    .map(|(key, value)| IndexValuePair {
                        index: keccak256::<[u8; 32]>(key.0),
                        value: U256::from_be_bytes(value.0),
                    })
                    .collect();
                if !diffs.is_empty() {
                    storage_diffs.push(AccountStorageDiff {
                        address: keccak256(address.0),
                        diffs,
                    });
                }
            }
        }

        let mut state_diff = Self {
            hash: H256::ZERO,
            parent_hash: alloy_consensus::constants::EMPTY_ROOT_HASH,
            new_accounts,
            deleted_accounts: vec![],
            storage_diffs,
            new_codes,
        };
        sort_block_storage_diff(&mut state_diff);
        state_diff
    }
}

/// Build a canonical bytes32 ID for a synthetic genesis transaction.
///
/// Layout: one-byte kind, eleven zero bytes, then the twenty-byte address.
fn genesis_tx_id(kind: u8, address: Address) -> String {
    let mut id = [0u8; 32];
    id[0] = kind;
    id[12..].copy_from_slice(address.as_slice());
    H256::from(id).to_string()
}

/// Build synthetic genesis transactions and traces (balance transfers + code deploys).
pub fn build_genesis_txs_and_traces(
    genesis: &alloy_genesis::Genesis,
) -> (Vec<DebankTransaction>, Vec<DebankTrace>) {
    let zero_addr = Address::ZERO;
    let mut tx_idx: u64 = 0;
    let mut txs = Vec::new();
    let mut traces = Vec::new();

    let mut sorted_addrs: Vec<&Address> = genesis.alloc.keys().collect();
    sorted_addrs.sort_by(|a, b| {
        a.to_string()
            .to_lowercase()
            .cmp(&b.to_string().to_lowercase())
    });

    for addr in sorted_addrs {
        let account = &genesis.alloc[addr];
        if account.balance > U256::ZERO {
            let tx_id = genesis_tx_id(1, *addr);
            txs.push(DebankTransaction {
                id: tx_id.clone(),
                from: zero_addr,
                to: *addr,
                status: true,
                transaction_index: tx_idx,
                value: account.balance,
                ..Default::default()
            });
            let trace_id = DebankTrace::calculate_id(vec![&tx_id, "", "0"]);
            traces.push(DebankTrace {
                id: trace_id,
                from_addr: zero_addr,
                to_addr: *addr,
                value: account.balance,
                call_create_type: "call".to_string(),
                call_type: "call".to_string(),
                tx_id,
                ..Default::default()
            });
            tx_idx += 1;
        }

        if let Some(ref code) = account.code
            && !code.is_empty()
        {
            let tx_id = genesis_tx_id(2, *addr);
            txs.push(DebankTransaction {
                id: tx_id.clone(),
                from: zero_addr,
                to: *addr,
                status: true,
                input: code.clone(),
                transaction_index: tx_idx,
                ..Default::default()
            });
            let trace_id = DebankTrace::calculate_id(vec![&tx_id, "", "0"]);
            traces.push(DebankTrace {
                id: trace_id,
                from_addr: zero_addr,
                to_addr: *addr,
                input: code.clone(),
                output: code.clone(),
                call_create_type: "create".to_string(),
                tx_id,
                ..Default::default()
            });
            tx_idx += 1;
        }
    }

    // Native token contract (0xeeee...eeee)
    let native_addr = crate::erc20_handle::NATIVE_TOKEN_ADDRESS;
    let native_tx_id = genesis_tx_id(3, native_addr);
    txs.push(DebankTransaction {
        id: native_tx_id.clone(),
        from: zero_addr,
        to: native_addr,
        status: true,
        transaction_index: tx_idx,
        ..Default::default()
    });
    let native_trace_id = DebankTrace::calculate_id(vec![&native_tx_id, "", "0"]);
    traces.push(DebankTrace {
        id: native_trace_id,
        from_addr: zero_addr,
        to_addr: native_addr,
        call_create_type: "create".to_string(),
        tx_id: native_tx_id,
        ..Default::default()
    });

    (txs, traces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, EmptyDB, InMemoryDB},
        interpreter::InstrStop as InstructionResult,
    };
    use evm2_inspectors::tracing::types::{CallTrace, CallTraceNode, TraceMemberOrder};
    use reth_trie_common::bundle_state::AccountStatus;

    #[test]
    fn create_and_create2_use_the_protocol_create_type() {
        assert_eq!(debank_call_types(CallKind::Create), ("create", ""));
        assert_eq!(debank_call_types(CallKind::Create2), ("create", ""));
        assert_eq!(
            debank_call_types(CallKind::DelegateCall),
            ("call", "delegatecall")
        );
    }

    #[test]
    fn child_of_failed_parent_has_an_error_message() {
        let root = Address::repeat_byte(0x11);
        let child = Address::repeat_byte(0x22);
        let mut arena = CallTraceArena::default();
        arena.nodes_mut()[0].trace = CallTrace {
            address: root,
            success: false,
            status: Some(InstructionResult::Revert),
            ..Default::default()
        };
        arena.nodes_mut()[0].children = vec![1];
        arena.nodes_mut()[0].ordering = vec![TraceMemberOrder::Call(0)];
        arena.nodes_mut().push(CallTraceNode {
            parent: Some(0),
            idx: 1,
            trace: CallTrace {
                depth: 1,
                address: child,
                success: true,
                status: Some(InstructionResult::Return),
                ..Default::default()
            },
            ..Default::default()
        });

        let (_, error_traces, _, _) = build_debank_traces(
            H256::repeat_byte(0x33),
            arena,
            &[
                (root, NativeStorageWrites::default()),
                (child, NativeStorageWrites::default()),
            ],
            &std::cell::RefCell::new(0),
        );
        let child_trace = error_traces
            .iter()
            .find(|trace| trace.to_addr == child)
            .unwrap();
        assert_eq!(child_trace.error, PARENT_CALL_FAILED_ERROR);
    }

    #[test]
    fn genesis_synthetic_ids_are_canonical_bytes32() {
        let balance_addr = Address::from([0x11; 20]);
        let code_addr = Address::from([0x22; 20]);
        let genesis = alloy_genesis::Genesis::default().extend_accounts([
            (
                balance_addr,
                alloy_genesis::GenesisAccount::default().with_balance(U256::from(1)),
            ),
            (
                code_addr,
                alloy_genesis::GenesisAccount::default()
                    .with_code(Some(Bytes::from_static(&[0x60, 0x00]))),
            ),
        ]);

        let (transactions, traces) = build_genesis_txs_and_traces(&genesis);
        let expected_ids = [
            "0x0100000000000000000000001111111111111111111111111111111111111111",
            "0x0200000000000000000000002222222222222222222222222222222222222222",
            "0x030000000000000000000000eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        ];
        assert_eq!(
            transactions
                .iter()
                .map(|transaction| transaction.id.as_str())
                .collect::<Vec<_>>(),
            expected_ids
        );
        assert!(
            transactions
                .iter()
                .all(|transaction| transaction.id.parse::<H256>().is_ok())
        );
        for (trace, transaction) in traces.iter().zip(&transactions) {
            assert_eq!(trace.tx_id, transaction.id);
        }
    }

    #[test]
    fn receipt_event_uses_raw_log_emitter() {
        let emitter = Address::repeat_byte(0xaa);
        let topic = H256::repeat_byte(0xbb);
        let log = Log::new_unchecked(emitter, vec![topic], Bytes::from_static(&[0xcc]));
        let event = DebankEvent::from(&log);
        let inspected_event = DebankEvent::from(&CallLog::from(log));

        assert_eq!(event.contract_id, emitter);
        assert_eq!(event.selector, topic.to_string());
        assert_eq!(event.data, Bytes::from_static(&[0xcc]));
        assert_eq!(inspected_event.contract_id, emitter);
    }

    #[test]
    fn bundle_state_diff_filters_restored_slots_and_deduplicates_code() {
        let changed = Address::repeat_byte(0x11);
        let clone = Address::repeat_byte(0x22);
        let deleted = Address::repeat_byte(0x33);
        let recreated = Address::repeat_byte(0x44);
        let changed_slot = U256::from(1);
        let restored_slot = U256::from(2);
        let recreated_slot = U256::from(3);
        let code = Bytes::from(vec![0x60, 0x00, 0x56]);
        let code_hash = keccak256(&code);
        let code = Bytecode::new_raw(code);

        let original = AccountInfo {
            balance: U256::from(10),
            nonce: 1,
            ..Default::default()
        };
        let present = AccountInfo {
            balance: U256::from(20),
            nonce: 2,
            code_hash,
            code: None,
            ..Default::default()
        };
        let cloned = AccountInfo {
            code_hash,
            code: Some(code.clone()),
            ..Default::default()
        };

        let mut bundle = BundleState::new(
            [
                (
                    changed,
                    Some(original.clone()),
                    Some(present),
                    [
                        (changed_slot, (U256::from(3), U256::from(4))),
                        (restored_slot, (U256::from(5), U256::from(5))),
                    ]
                    .into_iter()
                    .collect(),
                ),
                (clone, None, Some(cloned), Default::default()),
                (
                    recreated,
                    Some(original.clone()),
                    Some(AccountInfo {
                        balance: U256::from(30),
                        nonce: 1,
                        code_hash,
                        code: None,
                        ..Default::default()
                    }),
                    [(recreated_slot, (U256::from(7), U256::from(7)))]
                        .into_iter()
                        .collect(),
                ),
                (deleted, Some(original), None, Default::default()),
            ],
            std::iter::empty::<Vec<(Address, Option<Option<AccountInfo>>, Vec<(U256, U256)>)>>(),
            [(code_hash, code.clone())],
        );
        bundle.state.get_mut(&recreated).unwrap().status = AccountStatus::DestroyedChanged;

        assert_eq!(
            get_storage_contracts_from_bundle(&bundle),
            vec![changed, recreated]
        );

        // EVM2 stores deployed bytecode in the bundle table, not in account info.
        let mut post_db = InMemoryDB::new(EmptyDB::default());
        post_db.cache.contracts.insert(code_hash, code);
        for address in [changed, clone, recreated] {
            post_db.insert_account_info(&address, bundle.state[&address].info.clone().unwrap());
        }
        post_db.insert_account_storage(&changed, &changed_slot, &U256::from(4));
        post_db.insert_account_storage(&changed, &restored_slot, &U256::from(5));
        post_db.insert_account_storage(&recreated, &recreated_slot, &U256::from(7));
        let account_changesets = [changed, clone, recreated, deleted]
            .into_iter()
            .map(|address| AccountBeforeTx {
                address,
                info: bundle.state[&address]
                    .original_info
                    .as_ref()
                    .map(Into::into),
            })
            .collect();
        let storage_changesets = vec![
            (
                (1, changed).into(),
                StorageEntry {
                    key: H256::from(changed_slot.to_be_bytes()),
                    value: U256::from(3),
                },
            ),
            (
                (1, changed).into(),
                StorageEntry {
                    key: H256::from(restored_slot.to_be_bytes()),
                    value: U256::from(5),
                },
            ),
            (
                (1, recreated).into(),
                StorageEntry {
                    key: H256::from(recreated_slot.to_be_bytes()),
                    value: U256::from(7),
                },
            ),
        ];
        let destroyed_addresses = HashSet::from([deleted, recreated]);
        let canonical_diff = get_storage_diffs_from_changesets(
            account_changesets,
            storage_changesets,
            &destroyed_addresses,
            post_db,
        )
        .unwrap();
        let diff = get_storage_diffs_from_bundle(bundle, &mut InMemoryDB::new(EmptyDB::default()));
        assert_eq!(diff, canonical_diff);
        assert_eq!(diff.new_accounts.len(), 3);
        assert!(
            diff.new_accounts
                .iter()
                .any(|account| account.address == keccak256(recreated.0))
        );
        assert_eq!(diff.deleted_accounts.len(), 2);
        assert!(diff.deleted_accounts.contains(&keccak256(deleted.0)));
        assert!(diff.deleted_accounts.contains(&keccak256(recreated.0)));
        assert_eq!(diff.new_codes.len(), 1);
        assert_eq!(diff.new_codes[0].code_hash, code_hash);

        let storage = diff
            .storage_diffs
            .iter()
            .find(|account| account.address == keccak256(changed.0))
            .unwrap();
        assert_eq!(storage.diffs.len(), 1);
        assert_eq!(
            storage.diffs[0],
            IndexValuePair {
                index: keccak256::<[u8; 32]>(changed_slot.to_be_bytes()),
                value: U256::from(4),
            }
        );

        let recreated_storage = diff
            .storage_diffs
            .iter()
            .find(|account| account.address == keccak256(recreated.0))
            .unwrap();
        assert_eq!(
            recreated_storage.diffs,
            vec![IndexValuePair {
                index: keccak256::<[u8; 32]>(recreated_slot.to_be_bytes()),
                value: U256::from(7),
            }]
        );
    }

    #[test]
    fn native_precompile_storage_change_marks_frame_and_ancestors() {
        let root = Address::repeat_byte(0x44);
        let precompile = Address::repeat_byte(0x55);
        let mut arena = CallTraceArena::default();
        arena.nodes_mut()[0] = CallTraceNode {
            children: vec![1],
            ordering: vec![TraceMemberOrder::Call(0)],
            trace: CallTrace {
                success: true,
                address: root,
                kind: CallKind::Call,
                ..Default::default()
            },
            ..Default::default()
        };
        arena.nodes_mut().push(CallTraceNode {
            parent: Some(0),
            idx: 1,
            trace: CallTrace {
                depth: 1,
                success: true,
                address: precompile,
                kind: CallKind::Call,
                maybe_precompile: Some(true),
                ..Default::default()
            },
            ..Default::default()
        });
        let other_account_arena = arena.clone();
        let mut failed_child_arena = arena.clone();
        failed_child_arena.nodes_mut()[1].trace.success = false;
        let own_write = NativeStorageWrites {
            own: true,
            any: true,
        };

        let (traces, error_traces, _, _) = build_debank_traces(
            H256::repeat_byte(0xaa),
            arena,
            &[
                (root, NativeStorageWrites::default()),
                (precompile, own_write),
            ],
            &std::cell::RefCell::new(0),
        );

        assert!(error_traces.is_empty());
        let root_trace = traces.iter().find(|trace| trace.to_addr == root).unwrap();
        assert!(!root_trace.self_storage_change);
        assert!(root_trace.storage_change);
        let precompile_trace = traces
            .iter()
            .find(|trace| trace.to_addr == precompile)
            .unwrap();
        assert!(precompile_trace.self_storage_change);
        assert!(precompile_trace.storage_change);

        // A precompile that only writes other accounts, e.g. TIP20Factory initializing a new
        // token: the call changed storage, but not its own.
        let (traces, _, _, _) = build_debank_traces(
            H256::repeat_byte(0xaa),
            other_account_arena,
            &[
                (root, NativeStorageWrites::default()),
                (
                    precompile,
                    NativeStorageWrites {
                        own: false,
                        any: true,
                    },
                ),
            ],
            &std::cell::RefCell::new(0),
        );
        let root_trace = traces.iter().find(|trace| trace.to_addr == root).unwrap();
        assert!(root_trace.storage_change);
        let precompile_trace = traces
            .iter()
            .find(|trace| trace.to_addr == precompile)
            .unwrap();
        assert!(!precompile_trace.self_storage_change);
        assert!(precompile_trace.storage_change);

        // A failed child keeps its own flags, but its writes were rolled back and do not
        // propagate to the parent.
        let (traces, error_traces, _, _) = build_debank_traces(
            H256::repeat_byte(0xaa),
            failed_child_arena,
            &[
                (root, NativeStorageWrites::default()),
                (precompile, own_write),
            ],
            &std::cell::RefCell::new(0),
        );
        let root_trace = traces.iter().find(|trace| trace.to_addr == root).unwrap();
        assert!(!root_trace.storage_change);
        let precompile_trace = error_traces
            .iter()
            .find(|trace| trace.to_addr == precompile)
            .unwrap();
        assert!(precompile_trace.self_storage_change);
        assert!(precompile_trace.storage_change);
    }

    #[test]
    fn test_debank_tx_aa_fields_serialization() {
        let tx = DebankTransaction {
            id: "0xabc".to_string(),
            from: Address::ZERO,
            to: Address::ZERO,
            gas_limit: 100000,
            gas_price: 20000000000,
            gas_used: 50000,
            status: true,
            gas_fee_cap: 24000000000,
            gas_tip_cap: 0,
            input: Bytes::from(vec![0x09, 0x5e, 0xa7, 0xb3]),
            nonce: 1,
            transaction_index: 0,
            value: U256::ZERO,
            calls: Some(vec![
                TempoCall {
                    to: Some(
                        "0x20c0000000000000000000000000000000000000"
                            .parse()
                            .unwrap(),
                    ),
                    value: U256::ZERO,
                    input: Bytes::from(vec![0x09, 0x5e, 0xa7, 0xb3]),
                },
                TempoCall {
                    to: Some(
                        "0x99979c31c9785c4391dd02c00d981b30319add8f"
                            .parse()
                            .unwrap(),
                    ),
                    value: U256::ZERO,
                    input: Bytes::from(vec![0xae, 0x77, 0xc2, 0x37]),
                },
            ]),
            fee_token: Some(
                "0x20c0000000000000000000000000000000000000"
                    .parse()
                    .unwrap(),
            ),
            nonce_key: Some(U256::ZERO),
            valid_before: None,
            valid_after: None,
            signature_type: Some("webAuthn".to_string()),
            signature: Some(serde_json::json!({
                "type": "webAuthn",
                "r": "0xabc",
                "s": "0xdef",
                "pubKeyX": "0x111",
                "pubKeyY": "0x222",
                "webauthnData": "0x333"
            })),
            fee_payer_signature: None,
            key_authorization: None,
            aa_authorization_list: None,
            access_list: None,
            chain_id: Some(4217),
        };

        let json = serde_json::to_value(&tx).unwrap();

        // Verify AA fields present
        assert_eq!(json["chain_id"], 4217);
        assert_eq!(json["calls"].as_array().unwrap().len(), 2);
        assert_eq!(
            json["calls"][0]["to"],
            "0x20c0000000000000000000000000000000000000"
        );
        assert_eq!(
            json["calls"][1]["to"],
            "0x99979c31c9785c4391dd02c00d981b30319add8f"
        );
        assert_eq!(
            json["fee_token"],
            "0x20c0000000000000000000000000000000000000"
        );
        assert_eq!(json["signature_type"], "webAuthn");
        assert_eq!(json["signature"]["type"], "webAuthn");

        // Verify None fields omitted
        assert!(json.get("valid_before").is_none());
        assert!(json.get("valid_after").is_none());
        assert!(json.get("fee_payer_signature").is_none());
        assert!(json.get("key_authorization").is_none());
        assert!(json.get("aa_authorization_list").is_none());
        assert!(json.get("access_list").is_none());

        // Round-trip
        let deserialized: DebankTransaction = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.calls.as_ref().unwrap().len(), 2);
        assert_eq!(deserialized.fee_token, tx.fee_token);
        assert_eq!(deserialized.signature_type, tx.signature_type);
        assert!(deserialized.signature.is_some());
    }

    #[test]
    fn test_debank_tx_standard_omits_aa_fields() {
        let tx = DebankTransaction {
            id: "0xdef".to_string(),
            from: Address::ZERO,
            to: "0xf851abca1d0fd1df8eaba6de466a102996b7d7b2"
                .parse()
                .unwrap(),
            gas_limit: 21000,
            gas_price: 20000000000,
            gas_used: 21000,
            status: true,
            input: Bytes::default(),
            ..Default::default()
        };

        let json = serde_json::to_value(&tx).unwrap();

        // AA fields should be absent (skip_serializing_if = None)
        assert!(json.get("calls").is_none());
        assert!(json.get("fee_token").is_none());
        assert!(json.get("nonce_key").is_none());
        assert!(json.get("valid_before").is_none());
        assert!(json.get("valid_after").is_none());
        assert!(json.get("signature_type").is_none());
        assert!(json.get("signature").is_none());
        assert!(json.get("fee_payer_signature").is_none());
        assert!(json.get("key_authorization").is_none());
        assert!(json.get("aa_authorization_list").is_none());
        assert!(json.get("access_list").is_none());
        assert!(json.get("chain_id").is_none());
    }

    #[test]
    fn test_debank_tx_deserialize_ignores_unknown_fields() {
        // Simulate old consumer receiving new fields — should not fail
        let json = r#"{
            "id": "0x123",
            "from_addr": "0x0000000000000000000000000000000000000000",
            "to_addr": "0x0000000000000000000000000000000000000000",
            "gas_limit": 100000,
            "gas_price": 20000000000,
            "gas_used": 50000,
            "status": true,
            "max_fee_per_gas": 24000000000,
            "max_priority_fee_per_gas": 0,
            "input": "0x",
            "nonce": 1,
            "idx": 0,
            "value": "0x0",
            "calls": [{"to": "0x20c0000000000000000000000000000000000000", "value": "0x0", "input": "0x095ea7b3"}],
            "fee_token": "0x20c0000000000000000000000000000000000000",
            "nonce_key": "0x0",
            "signature_type": "webAuthn",
            "some_future_field": "should be ignored"
        }"#;

        let tx: DebankTransaction = serde_json::from_str(json).unwrap();
        assert_eq!(tx.calls.as_ref().unwrap().len(), 1);
        assert_eq!(tx.signature_type, Some("webAuthn".to_string()));
    }

    #[test]
    fn test_debank_tx_backward_compatible_deserialize() {
        // Simulate new consumer reading old format without AA fields
        let json = r#"{
            "id": "0x456",
            "from_addr": "0x0000000000000000000000000000000000000000",
            "to_addr": "0x0000000000000000000000000000000000000000",
            "gas_limit": 21000,
            "gas_price": 20000000000,
            "gas_used": 21000,
            "status": true,
            "max_fee_per_gas": 0,
            "max_priority_fee_per_gas": 0,
            "input": "0x",
            "nonce": 0,
            "idx": 0,
            "value": "0x0"
        }"#;

        let tx: DebankTransaction = serde_json::from_str(json).unwrap();
        assert!(tx.calls.is_none());
        assert!(tx.fee_token.is_none());
        assert!(tx.nonce_key.is_none());
        assert!(tx.signature_type.is_none());
    }
}
