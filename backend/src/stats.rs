use bitcoin::{
    absolute::LockTime, error::UnprefixedHexError, script::Instruction, Amount, CompactTarget,
    Network, Target, Transaction, Txid,
};
use bitcoin_pool_identification::{default_data, Pool, PoolIdentification};
use chrono::DateTime;
use diesel::prelude::*;
use log::{debug, error};
use rawtx_rs::{
    input::InputInscriptionDetection, input::InputType, output::OpReturnFlavor, output::OutputType,
    script::DEREncoding, script::SignatureType, tx::TxInfo,
};
use statrs::statistics::Data;
use statrs::statistics::OrderStatistics;
use std::{collections::HashSet, error, fmt, num::ParseIntError};

use crate::rest::{Block, ScriptPubkeyType};

pub(crate) const UNKNOWN_POOL_ID: i32 = 0;
const P2A_DUST_THRESHOLD: u64 = 240;

// The version we want the stats in the database to be and, at
// the same time also the stats_version we set when generating
// and writing stats to the database.
// History:
// version 0: default db version
// version 1: initial version
// version 2: add coinbase locktime stats
// version 3: add coinbase output stats
// version 4: add UTXO spend age stats
// version 5: add coinbase_unclaimed_sat
// version 6: add inscription stats
// version 7: add block hash
// version 8: add sigops
// version 9: fix the too-high locktime and the anchor spend input counters
pub const STATS_VERSION: i32 = 9;

#[derive(Debug)]
pub enum StatsError {
    /// The block has no transactions, not even a coinbase.
    NoTransactions,
    TxInfo(rawtx_rs::tx::TxInfoError),
    BitcoinEncode(bitcoin::consensus::encode::Error),
    ParseInt(ParseIntError),
    UnprefixedHex(UnprefixedHexError),
    /// The stats code panicked. Carries the panic message.
    Panic(String),
}

impl fmt::Display for StatsError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            StatsError::NoTransactions => write!(f, "Block without transactions"),
            StatsError::TxInfo(e) => write!(f, "Bitcoin Script Error: {:?}", e),
            StatsError::BitcoinEncode(e) => write!(f, "Bitcoin Encode Error: {:?}", e),
            StatsError::ParseInt(e) => write!(f, "Parse Int Error: {:?}", e),
            StatsError::UnprefixedHex(e) => write!(f, "Unprefixed Hex Error: {:?}", e),
            StatsError::Panic(message) => write!(f, "Panic while generating stats: {}", message),
        }
    }
}

impl error::Error for StatsError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match *self {
            StatsError::NoTransactions => None,
            StatsError::TxInfo(ref e) => Some(e),
            StatsError::BitcoinEncode(ref e) => Some(e),
            StatsError::ParseInt(ref e) => Some(e),
            StatsError::UnprefixedHex(ref e) => Some(e),
            StatsError::Panic(_) => None,
        }
    }
}

impl From<rawtx_rs::tx::TxInfoError> for StatsError {
    fn from(e: rawtx_rs::tx::TxInfoError) -> Self {
        StatsError::TxInfo(e)
    }
}

impl From<bitcoin::consensus::encode::Error> for StatsError {
    fn from(e: bitcoin::consensus::encode::Error) -> Self {
        StatsError::BitcoinEncode(e)
    }
}

impl From<ParseIntError> for StatsError {
    fn from(e: ParseIntError) -> Self {
        StatsError::ParseInt(e)
    }
}

impl From<UnprefixedHexError> for StatsError {
    fn from(e: UnprefixedHexError) -> Self {
        StatsError::UnprefixedHex(e)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub block: BlockStats,
    pub tx: TxStats,
    pub input: InputStats,
    pub output: OutputStats,
    pub feerate: FeerateStats,
    pub script: ScriptStats,
}

impl Stats {
    pub fn from_block(block: Block) -> Result<Stats, StatsError> {
        // Every block has a coinbase transaction, and the stats below rely on
        // it being there.
        if block.txdata.is_empty() {
            return Err(StatsError::NoTransactions);
        }
        let timestamp =
            DateTime::from_timestamp(block.time as i64, 0).expect("invalid block header timestamp");
        let date = timestamp.format("%Y-%m-%d").to_string();
        let (tx_infos, txns, sigops) = decode_transactions(&block)?;

        // TODO: if we ever wanted to generate stats on a network other than
        // mainnet and do pool identification, we'd need to be able to change
        // the network here.
        let pools = default_data(Network::Bitcoin);

        Ok(Stats {
            block: BlockStats::from_block(&block, date.clone(), &tx_infos, sigops, &pools)?,
            tx: TxStats::from_block(&block, date.clone(), &tx_infos, &txns),
            input: InputStats::from_block(&block, date.clone(), &tx_infos, &txns),
            output: OutputStats::from_block(&block, date.clone(), &tx_infos),
            script: ScriptStats::from_block(&block, date.clone(), &tx_infos),
            feerate: FeerateStats::from_block(&block, date.clone(), &tx_infos),
        })
    }
}

/// Decodes the raw transactions of a block. Returns the `TxInfo` and the
/// decoded transaction for each of them, in block order, and the number of
/// sigops in all of them.
fn decode_transactions(
    block: &Block,
) -> Result<(Vec<TxInfo>, Vec<Transaction>, usize), StatsError> {
    let mut tx_infos: Vec<TxInfo> = Vec::with_capacity(block.txdata.len());
    let mut txns: Vec<Transaction> = Vec::with_capacity(block.txdata.len());
    let mut sigops: usize = 0;
    for tx in block.txdata.iter() {
        let tx: Transaction = bitcoin::consensus::deserialize(&tx.raw)?;
        match TxInfo::new(&tx) {
            Ok(txinfo) => {
                // TxInfo counts the sigops while it detects the input and
                // output types. This is cheaper than counting them on the
                // Transaction, which would re-run the type detection.
                sigops += txinfo.sigops();
                tx_infos.push(txinfo);
                txns.push(tx);
            }
            Err(e) => {
                error!(
                    "Could not create TxInfo for {} in block {}: {}",
                    tx.compute_txid(),
                    block.height,
                    e
                );
                return Err(StatsError::TxInfo(e));
            }
        }
    }
    Ok((tx_infos, txns, sigops))
}

#[derive(Queryable, Selectable, Insertable, AsChangeset, Clone, Debug, PartialEq)]
#[diesel(table_name = crate::schema::block_stats)]
#[diesel(primary_key(height))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct BlockStats {
    /// The version of stats we have for this block. If the stats version is too
    /// old, we need to update the stats.
    pub stats_version: i32,

    pub height: i64,
    pub date: String,

    pub version: i32,
    pub nonce: i32,
    pub bits: i32,
    /// Low-presision block difficulty. Stored as i64 as SQLite doesn't support
    /// f64 nor u128.
    pub difficulty: i64,
    /// Low-presision log2(work) for this block. Not to be confused with Bitcoin Core's cumulative log2_work
    /// for a block at a given height. This one is not cumulative.
    pub log2_work: f32,

    /// the size of the block in bytes
    pub size: i64,
    /// the size of the block excluding the witness data.
    pub stripped_size: i64,
    /// the virtual size of the block in bytes (ceil(weight / 4.0))
    pub vsize: i64,
    /// the size of the block in bytes
    pub weight: i64,
    /// the block is empty (no tx besides the coinbase tx)
    pub empty: bool,

    /// Coinbase output amounts (sum)
    pub coinbase_output_amount: i64,
    /// Coinbase transactoin weight
    pub coinbase_weight: i64,
    /// the coinbase locktime has a (non zero) value set. This locktime might not be enforced.
    pub coinbase_locktime_set: bool,
    /// The coinbase locktime as a bip54 value set:
    /// from https://github.com/bitcoin/bips/blob/master/bip-0054.md:
    /// > The coinbase transaction's nLockTime field must be set to the height of the block minus 1 and its nSequence field must not be equal to 0xffffffff.
    pub coinbase_locktime_set_bip54: bool,
    /// Satoshis that miners did not claim: expected_subsidy + total_tx_fees - coinbase_output_amount.
    /// A non-zero value means the miner destroyed coins by not claiming the full reward.
    pub coinbase_unclaimed_sat: i64,

    /// number of transactions in the block
    pub transactions: i32,
    /// number of payments in the block
    pub payments: i32,
    /// count of payments made by SegWit spending transactions
    pub payments_segwit_spending_tx: i32,
    /// count of payments made by Taproot spending transactions
    pub payments_taproot_spending_tx: i32,
    /// count of payments where the transaction signals RBF
    pub payments_signaling_explicit_rbf: i32,

    /// number of inputs spent in this block
    pub inputs: i32,
    /// number of outputs created in this block
    pub outputs: i32,
    /// the pool id, if the pool could be identified. If the pool is unknown,
    /// the id will be 0. See the IDs in https://github.com/bitcoin-data/mining-pools/blob/generated/pool-list.json
    pub pool_id: i32,

    /// the block hash
    pub hash: String,

    /// The block's legacy sigop count, summed over all transactions.
    pub sigops: i32,
}

impl BlockStats {
    pub fn from_block(
        block: &Block,
        date: String,
        tx_infos: &[TxInfo],
        sigops: usize,
        pools: &[Pool],
    ) -> Result<BlockStats, StatsError> {
        let height = block.height;
        let coinbase_tx: Transaction = bitcoin::consensus::deserialize(
            &block
                .txdata
                .first()
                .expect("block should have a coinbase tx")
                .raw,
        )?;
        let pool_id: i32 = match coinbase_tx.identify_pool(Network::Bitcoin, pools) {
            Some(result) => {
                debug!(
                    "Identified pool '{}' at height {} with method '{:?}'",
                    result.pool.name, height, result.identification_method
                );
                result.pool.id as i32
            }
            None => {
                debug!("Could not identify pool at height {}", height);
                UNKNOWN_POOL_ID
            }
        };

        let target = Target::from_compact(CompactTarget::from_unprefixed_hex(&block.bits)?);

        let coinbase_output_amount: u64 = coinbase_tx
            .output
            .iter()
            .map(|o| o.value.to_sat())
            .sum::<u64>();
        let total_fees: u64 = block
            .txdata
            .iter()
            .skip(1)
            .map(|tx| tx.fee.unwrap_or_default().to_sat())
            .sum();
        let expected_subsidy: u64 = 5_000_000_000u64 >> (height as u64 / 210_000);
        let coinbase_unclaimed_sat: i64 =
            (expected_subsidy + total_fees).saturating_sub(coinbase_output_amount) as i64;

        Ok(BlockStats {
            stats_version: STATS_VERSION,
            height,
            date: date.to_string(),
            version: block.version.to_consensus(),
            nonce: block.nonce as i32,
            bits: i32::from_str_radix(&block.bits, 16)?,
            difficulty: target.difficulty_float() as i64,
            log2_work: target.to_work().log2() as f32,
            pool_id,
            hash: block.hash.to_string(),

            size: block.size,
            stripped_size: block.stripped_size,
            vsize: block.txdata.iter().map(|x| x.vsize).sum::<u32>() as i64,
            weight: block.weight.to_wu() as i64,
            empty: block.txdata.len() == 1,

            coinbase_output_amount: coinbase_output_amount as i64,
            coinbase_weight: coinbase_tx.weight().to_wu() as i64,
            coinbase_unclaimed_sat,

            coinbase_locktime_set: coinbase_tx.lock_time != LockTime::ZERO,
            // from https://github.com/bitcoin/bips/blob/master/bip-0054.md:
            // > The coinbase transaction's nLockTime field must be set to the height of
            // > the block minus 1 and its nSequence field must not be equal to 0xffffffff.
            coinbase_locktime_set_bip54: coinbase_tx.lock_time.to_consensus_u32() as i64
                == height - 1
                && coinbase_tx
                    .input
                    .iter()
                    .any(|i| i.sequence.enables_absolute_lock_time()),

            transactions: block.txdata.len() as i32,
            payments: tx_infos.iter().map(|ti| ti.payments()).sum::<u32>() as i32,
            payments_segwit_spending_tx: tx_infos
                .iter()
                .filter(|ti| ti.is_spending_segwit())
                .map(|ti| ti.payments())
                .sum::<u32>() as i32,
            payments_taproot_spending_tx: tx_infos
                .iter()
                .filter(|ti| ti.is_spending_taproot())
                .map(|ti| ti.payments())
                .sum::<u32>() as i32,
            payments_signaling_explicit_rbf: tx_infos
                .iter()
                .filter(|ti| ti.is_signaling_explicit_rbf_replicability())
                .map(|ti| ti.payments())
                .sum::<u32>() as i32,

            inputs: block.txdata.iter().map(|tx| tx.input.len()).sum::<usize>() as i32,
            outputs: block.txdata.iter().map(|tx| tx.output.len()).sum::<usize>() as i32,

            sigops: sigops as i32,
        })
    }
}

#[derive(Queryable, Selectable, Insertable, AsChangeset, Clone, Default, Debug, PartialEq)]
#[diesel(table_name = crate::schema::tx_stats)]
#[diesel(primary_key(height))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct TxStats {
    pub height: i64,
    pub date: String,

    // number of version 1 transactions
    pub tx_version_1: i32,
    // number of version 2 transactions
    pub tx_version_2: i32,
    // number of version 3 transactions
    pub tx_version_3: i32,
    // number of transactions with an unknown version (might change once there are proposals to use e.g. version=4)
    pub tx_version_unknown: i32,

    pub tx_output_amount: i64,

    pub tx_spending_segwit: i32,
    pub tx_spending_only_segwit: i32,
    pub tx_spending_only_legacy: i32,
    pub tx_spending_only_taproot: i32,
    pub tx_spending_segwit_and_legacy: i32,
    pub tx_spending_nested_segwit: i32,
    pub tx_spending_native_segwit: i32,
    pub tx_spending_taproot: i32,

    pub tx_bip69_compliant: i32,
    pub tx_signaling_explicit_rbf: i32,

    pub tx_1_input: i32,
    pub tx_1_output: i32,
    pub tx_1_input_1_output: i32,
    pub tx_1_input_2_output: i32,
    pub tx_spending_newly_created_utxos: i32,
    pub tx_spending_ephemeral_dust: i32,

    pub tx_inscriptions: i32,

    pub tx_timelock_height: i32,
    pub tx_timelock_timestamp: i32,
    pub tx_timelock_not_enforced: i32,
    pub tx_timelock_too_high: i32,
}

impl TxStats {
    pub fn from_block(
        block: &Block,
        date: String,
        tx_infos: &[TxInfo],
        txns: &[Transaction],
    ) -> TxStats {
        let height = block.height;
        let mut s = TxStats::default();

        let mut txids_in_this_block: HashSet<&Txid> = HashSet::with_capacity(block.txdata.len());
        let mut ephemeral_dust_outpoints_in_this_block: HashSet<(&Txid, u32)> = HashSet::new();

        s.height = height;
        s.date = date;

        for (tx, (tx_info, btc_tx)) in block.txdata.iter().zip(tx_infos.iter().zip(txns.iter())) {
            match tx.version {
                1 => s.tx_version_1 += 1,
                2 => s.tx_version_2 += 1,
                3 => s.tx_version_3 += 1,
                _ => s.tx_version_unknown += 1,
            }

            s.tx_output_amount += tx_info.output_value_sum().to_sat() as i64;

            if tx_info.is_spending_segwit() {
                s.tx_spending_segwit += 1;
                if tx_info.is_spending_native_segwit() {
                    s.tx_spending_native_segwit += 1;
                }
                if tx_info.is_spending_nested_segwit() {
                    s.tx_spending_nested_segwit += 1;
                }
                if tx_info.is_spending_taproot() {
                    s.tx_spending_taproot += 1;
                }
            }

            if tx_info.is_spending_segwit_and_legacy() {
                s.tx_spending_segwit_and_legacy += 1;
            }

            if tx_info.is_only_spending_legacy() {
                s.tx_spending_only_legacy += 1;
            } else if tx_info.is_only_spending_segwit() {
                s.tx_spending_only_segwit += 1;
                if tx_info.is_only_spending_taproot() {
                    s.tx_spending_only_taproot += 1;
                }
            }

            if tx_info.is_bip69_compliant() {
                s.tx_bip69_compliant += 1;
            }

            if tx_info.is_signaling_explicit_rbf_replicability() {
                s.tx_signaling_explicit_rbf += 1;
            }

            if btc_tx
                .input
                .iter()
                .any(|input| input.reveals_inscription().unwrap_or(false))
            {
                s.tx_inscriptions += 1;
            }

            if tx.input.len() == 1 {
                s.tx_1_input += 1;
                match tx.output.len() {
                    1 => s.tx_1_input_1_output += 1,
                    2 => s.tx_1_input_2_output += 1,
                    _ => (),
                }
            }
            if tx.output.len() == 1 {
                s.tx_1_output += 1;
            }

            let mut tx_spending_newly_created_utxos = false;
            let mut tx_spending_ephemeral_dust = false;
            for (txid, vout) in tx.input.iter().filter_map(|i| match (&i.txid, &i.vout) {
                (Some(txid), Some(vout)) => Some((txid, vout)),
                _ => None,
            }) {
                tx_spending_newly_created_utxos |= txids_in_this_block.contains(txid);
                tx_spending_ephemeral_dust |= ephemeral_dust_outpoints_in_this_block
                    .take(&(txid, *vout))
                    .is_some()
                    && tx.version == 3
                    // We filter for non-coinbase inputs above, so Bitcoin Core
                    // reports a fee for this transaction. If it ever doesn't,
                    // we can't tell whether the child paid for the dust, so we
                    // don't count it.
                    && tx.fee.is_some_and(|fee| fee != Amount::ZERO)
                    && tx.vsize <= 1_000;

                if (tx_spending_ephemeral_dust || ephemeral_dust_outpoints_in_this_block.is_empty())
                    && tx_spending_newly_created_utxos
                {
                    break;
                }
            }
            s.tx_spending_newly_created_utxos += i32::from(tx_spending_newly_created_utxos);
            s.tx_spending_ephemeral_dust += i32::from(tx_spending_ephemeral_dust);

            // A parent is always ordered before the child in the transaction list of a block, so we can insert the
            // parent here, and detect any children of this parent in subsequent iterations of the loop
            txids_in_this_block.insert(&tx.txid);

            // We do not include any cases of ephemeral dust on coinbase transactions (these transactions have their
            // `tx.fee` set to `None`); we are only interested in cases of ephemeral dust that could have been submitted
            // via the p2p network.
            if tx.version == 3 && tx.fee == Some(Amount::ZERO) && tx.vsize <= 10_000 {
                let staged_ephemeral_dust_outpoints: Vec<_> = tx
                    .output
                    .iter()
                    .filter_map(|output| {
                        (output.value < output.script_pub_key.script.minimal_non_dust())
                            .then_some((&tx.txid, output.n))
                    })
                    .collect();

                // A transaction with more than 1 dust output was likely submitted out-of-band, so don't count them in
                // the `tx_spending_ephemeral_dust` tally
                if staged_ephemeral_dust_outpoints.len() == 1 {
                    ephemeral_dust_outpoints_in_this_block.extend(staged_ephemeral_dust_outpoints);
                }
            }

            if tx.lock_time.is_block_height() && tx.lock_time.to_consensus_u32() > 0 {
                s.tx_timelock_height += 1;
            } else if tx.lock_time.is_block_time() {
                s.tx_timelock_timestamp += 1;
            }

            if tx.lock_time.to_consensus_u32() > 0 && !tx.is_lock_time_enabled() {
                s.tx_timelock_not_enforced += 1;
            }

            // A transaction is only final in a block if its height locktime is
            // *below* the height of that block, so a locktime equal to the
            // block height is already too high to be satisfied here. A locktime
            // of zero is no locktime at all, which matters in the genesis block.
            if tx.lock_time.is_block_height()
                && tx.lock_time.to_consensus_u32() > 0
                && tx.lock_time.to_consensus_u32() >= height as u32
            {
                s.tx_timelock_too_high += 1;
            }
        }

        s
    }
}

#[derive(Queryable, Selectable, Insertable, AsChangeset, Clone, Default, Debug, PartialEq)]
#[diesel(table_name = crate::schema::script_stats)]
#[diesel(primary_key(height))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct ScriptStats {
    height: i64,
    date: String,

    pubkeys: i32,
    pubkeys_compressed: i32,
    pubkeys_uncompressed: i32,
    pubkeys_compressed_inputs: i32,
    pubkeys_uncompressed_inputs: i32,
    pubkeys_compressed_outputs: i32,
    pubkeys_uncompressed_outputs: i32,

    sigs_schnorr: i32,
    sigs_ecdsa: i32,
    sigs_ecdsa_not_strict_der: i32,
    sigs_ecdsa_strict_der: i32,

    sigs_ecdsa_length_less_70byte: i32,
    sigs_ecdsa_length_70byte: i32,
    sigs_ecdsa_length_71byte: i32,
    sigs_ecdsa_length_72byte: i32,
    sigs_ecdsa_length_73byte: i32,
    sigs_ecdsa_length_74byte: i32,
    sigs_ecdsa_length_75byte_or_more: i32,

    sigs_ecdsa_low_r: i32,
    sigs_ecdsa_high_r: i32,
    sigs_ecdsa_low_s: i32,
    sigs_ecdsa_high_s: i32,
    sigs_ecdsa_high_rs: i32,
    sigs_ecdsa_low_rs: i32,
    sigs_ecdsa_low_r_high_s: i32,
    sigs_ecdsa_high_r_low_s: i32,

    sigs_sighashes: i32,
    sigs_sighash_all: i32,
    sigs_sighash_none: i32,
    sigs_sighash_single: i32,
    sigs_sighash_all_acp: i32,
    sigs_sighash_none_acp: i32,
    sigs_sighash_single_acp: i32,
}

impl ScriptStats {
    pub fn from_block(block: &Block, date: String, tx_infos: &[TxInfo]) -> ScriptStats {
        let height = block.height;
        let mut s = Self {
            height,
            date,
            ..Default::default()
        };

        for (_, tx_info) in block.txdata.iter().zip(tx_infos.iter()) {
            for input in tx_info.input_infos.iter() {
                // pubkey stats
                for pubkey in input.pubkey_stats.iter() {
                    s.pubkeys += 1;
                    if pubkey.compressed {
                        s.pubkeys_compressed += 1;
                        s.pubkeys_compressed_inputs += 1;
                    } else {
                        s.pubkeys_uncompressed += 1;
                        s.pubkeys_uncompressed_inputs += 1;
                    }
                }

                // signature stats
                for sig in input.signature_info.iter() {
                    if matches!(sig.signature, SignatureType::Schnorr(_)) {
                        s.sigs_schnorr += 1;
                    } else if matches!(sig.signature, SignatureType::Ecdsa(_)) {
                        s.sigs_ecdsa += 1;
                        if sig.der_encoded == DEREncoding::Valid {
                            s.sigs_ecdsa_strict_der += 1;
                        } else {
                            s.sigs_ecdsa_not_strict_der += 1;
                        }
                        match sig.length {
                            // rawtx-rs never hands us a signature shorter than
                            // nine bytes, but a strange signature is still a
                            // short one and must not take the stats down.
                            ..=69 => s.sigs_ecdsa_length_less_70byte += 1,
                            70 => s.sigs_ecdsa_length_70byte += 1,
                            71 => s.sigs_ecdsa_length_71byte += 1,
                            72 => s.sigs_ecdsa_length_72byte += 1,
                            73 => s.sigs_ecdsa_length_73byte += 1,
                            74 => s.sigs_ecdsa_length_74byte += 1,
                            75.. => s.sigs_ecdsa_length_75byte_or_more += 1,
                        }

                        let is_r_low = sig.low_r();
                        let is_s_low = sig.low_s();

                        if is_r_low {
                            s.sigs_ecdsa_low_r += 1;
                        } else {
                            s.sigs_ecdsa_high_r += 1;
                        }

                        if is_s_low {
                            s.sigs_ecdsa_low_s += 1;
                        } else {
                            s.sigs_ecdsa_high_s += 1;
                        }

                        if is_r_low && is_s_low {
                            s.sigs_ecdsa_low_rs += 1;
                        } else if !is_r_low && !is_s_low {
                            s.sigs_ecdsa_high_rs += 1;
                        } else if is_r_low && !is_s_low {
                            s.sigs_ecdsa_low_r_high_s += 1;
                        } else if !is_r_low && is_s_low {
                            s.sigs_ecdsa_high_r_low_s += 1;
                        }

                        s.sigs_sighashes += 1;
                        match sig.sig_hash {
                            0x01 => s.sigs_sighash_all += 1,
                            0x02 => s.sigs_sighash_none += 1,
                            0x03 => s.sigs_sighash_single += 1,
                            0x81 => s.sigs_sighash_all_acp += 1,
                            0x82 => s.sigs_sighash_none_acp += 1,
                            0x83 => s.sigs_sighash_single_acp += 1,
                            _ => (),
                        }
                    }
                }
            }

            for output in tx_info.output_infos.iter() {
                // pubkey stats
                for pubkey in output.pubkey_stats.iter() {
                    s.pubkeys += 1;
                    if pubkey.compressed {
                        s.pubkeys_compressed += 1;
                        s.pubkeys_compressed_outputs += 1;
                    } else {
                        s.pubkeys_uncompressed += 1;
                        s.pubkeys_uncompressed_outputs += 1;
                    }
                }
            }
        }
        s
    }
}

#[derive(Queryable, Selectable, Insertable, AsChangeset, Clone, Default, Debug, PartialEq)]
#[diesel(table_name = crate::schema::input_stats)]
#[diesel(primary_key(height))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct InputStats {
    height: i64,
    date: String,

    inputs_spending_legacy: i32,
    inputs_spending_segwit: i32,
    inputs_spending_taproot: i32,
    inputs_spending_nested_segwit: i32,
    inputs_spending_native_segwit: i32,
    inputs_spending_multisig: i32,
    inputs_spending_p2ms_multisig: i32,
    inputs_spending_p2sh_multisig: i32,
    inputs_spending_nested_p2wsh_multisig: i32,
    inputs_spending_p2wsh_multisig: i32,

    inputs_p2pk: i32,
    inputs_p2pkh: i32,
    inputs_nested_p2wpkh: i32,
    inputs_p2wpkh: i32,
    inputs_p2ms: i32,
    inputs_p2sh: i32,
    inputs_nested_p2wsh: i32,
    inputs_p2wsh: i32,
    inputs_coinbase: i32,
    inputs_witness_coinbase: i32,
    inputs_p2tr_keypath: i32,
    inputs_p2tr_scriptpath: i32,
    inputs_p2a: i32,
    inputs_p2a_dust: i32,
    inputs_unknown: i32,

    inputs_spend_in_same_block: i32,

    inputs_spending_prev_1_blocks: i32,
    inputs_spending_prev_6_blocks: i32,
    inputs_spending_prev_144_blocks: i32,
    inputs_spending_prev_2016_blocks: i32,

    inputs_inscriptions: i32,
}

impl InputStats {
    pub fn from_block(
        block: &Block,
        date: String,
        tx_infos: &[TxInfo],
        txns: &[Transaction],
    ) -> InputStats {
        let height = block.height;
        let txids_in_this_block: HashSet<Txid> = block.txdata.iter().map(|tx| tx.txid).collect();

        let mut s = Self {
            height,
            date,
            ..Default::default()
        };

        for (tx, (tx_info, btc_tx)) in block.txdata.iter().zip(tx_infos.iter().zip(txns.iter())) {
            for (tx_input, input) in tx.input.iter().zip(tx_info.input_infos.iter()) {
                if input.is_spending_legacy() {
                    s.inputs_spending_legacy += 1;
                }
                if input.is_spending_segwit() {
                    s.inputs_spending_segwit += 1;
                }
                if input.is_spending_taproot() {
                    s.inputs_spending_taproot += 1;
                }
                if input.is_spending_nested_segwit() {
                    s.inputs_spending_nested_segwit += 1;
                }
                if input.is_spending_native_segwit() {
                    s.inputs_spending_native_segwit += 1;
                }
                if input.is_spending_multisig() {
                    s.inputs_spending_multisig += 1;
                    match input.in_type {
                        InputType::P2ms => s.inputs_spending_p2ms_multisig += 1,
                        InputType::P2shP2wsh => s.inputs_spending_nested_p2wsh_multisig += 1,
                        InputType::P2wsh => s.inputs_spending_p2wsh_multisig += 1,
                        InputType::P2sh => s.inputs_spending_p2sh_multisig += 1,
                        _ => (),
                    }
                }

                // The output being spent decides whether an input is an anchor
                // spend; the input alone can't tell. An anchor spend is counted
                // in inputs_p2a below and in no other type: it is usually empty
                // and would look unknown here, and one carrying a witness
                // (non-standard, but valid) would look like the type its
                // witness resembles.
                let spends_anchor = tx_input.prevout.as_ref().is_some_and(|prevout| {
                    matches!(prevout.script_pub_key.type_, ScriptPubkeyType::Anchor)
                });
                match input.in_type {
                    _ if spends_anchor => (),
                    InputType::P2pk | InputType::P2pkLaxDer => s.inputs_p2pk += 1,
                    InputType::P2pkh | InputType::P2pkhLaxDer => s.inputs_p2pkh += 1,
                    InputType::P2shP2wpkh => s.inputs_nested_p2wpkh += 1,
                    InputType::P2wpkh => s.inputs_p2wpkh += 1,
                    InputType::P2ms | InputType::P2msLaxDer => s.inputs_p2ms += 1,
                    InputType::P2sh => s.inputs_p2sh += 1,
                    InputType::P2shP2wsh => s.inputs_nested_p2wsh += 1,
                    InputType::P2wsh => s.inputs_p2wsh += 1,
                    InputType::Coinbase => s.inputs_coinbase += 1,
                    InputType::CoinbaseWitness => s.inputs_witness_coinbase += 1,
                    InputType::P2trkp => s.inputs_p2tr_keypath += 1,
                    InputType::P2trsp => s.inputs_p2tr_scriptpath += 1,
                    InputType::Unknown | InputType::P2a => s.inputs_unknown += 1,
                }
            }
            for input in tx.input.iter() {
                let (Some(txid), Some(prevout)) = (&input.txid, &input.prevout) else {
                    // coinbase input
                    continue;
                };
                // Bitcoin Core reports the block's own height for an output
                // created in this very block, which gives an age of zero below.
                // The txid check is kept as a safety net in case a node ever
                // reports a height of zero instead.
                let is_same_block = txids_in_this_block.contains(txid);
                if is_same_block {
                    s.inputs_spend_in_same_block += 1;
                }

                if matches!(prevout.script_pub_key.type_, ScriptPubkeyType::Anchor) {
                    s.inputs_p2a += 1;

                    if prevout.value < bitcoin::Amount::from_sat(P2A_DUST_THRESHOLD) {
                        s.inputs_p2a_dust += 1;
                    }
                }

                let confirmation_age = if is_same_block {
                    0
                } else {
                    height - prevout.height
                };
                if confirmation_age <= 1 {
                    s.inputs_spending_prev_1_blocks += 1;
                }
                if confirmation_age <= 6 {
                    s.inputs_spending_prev_6_blocks += 1;
                }
                if confirmation_age <= 144 {
                    s.inputs_spending_prev_144_blocks += 1;
                }
                if confirmation_age <= 2016 {
                    s.inputs_spending_prev_2016_blocks += 1;
                }
            }

            for input in btc_tx.input.iter() {
                if input.reveals_inscription().unwrap_or(false) {
                    s.inputs_inscriptions += 1;
                }
            }
        }
        s
    }
}

#[derive(Queryable, Selectable, Insertable, AsChangeset, Clone, Default, Debug, PartialEq)]
#[diesel(table_name = crate::schema::output_stats)]
#[diesel(primary_key(height))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct OutputStats {
    height: i64,
    date: String,

    outputs_p2pk: i32,
    outputs_p2pkh: i32,
    outputs_p2wpkh: i32,
    outputs_p2ms: i32,
    outputs_p2sh: i32,
    outputs_p2wsh: i32,
    outputs_opreturn: i32,
    outputs_p2tr: i32,
    outputs_p2a: i32,
    outputs_p2a_dust: i32,
    outputs_unknown: i32,

    outputs_p2pk_amount: i64,
    outputs_p2pkh_amount: i64,
    outputs_p2wpkh_amount: i64,
    outputs_p2ms_amount: i64,
    outputs_p2sh_amount: i64,
    outputs_p2wsh_amount: i64,
    outputs_p2tr_amount: i64,
    outputs_p2a_amount: i64,
    outputs_opreturn_amount: i64,
    outputs_unknown_amount: i64,

    outputs_opreturn_omnilayer: i32,
    outputs_opreturn_stacks_block_commit: i32,
    outputs_opreturn_bip47_payment_code: i32,
    outputs_opreturn_coinbase_rsk: i32,
    outputs_opreturn_coinbase_coredao: i32,
    outputs_opreturn_coinbase_exsat: i32,
    outputs_opreturn_coinbase_hathor: i32,
    outputs_opreturn_coinbase_witness_commitment: i32,
    outputs_opreturn_runestone: i32,
    outputs_opreturn_bytes: i64,

    outputs_coinbase: i32,
    outputs_coinbase_p2pk: i32,
    outputs_coinbase_p2pkh: i32,
    outputs_coinbase_p2wpkh: i32,
    outputs_coinbase_p2ms: i32,
    outputs_coinbase_p2sh: i32,
    outputs_coinbase_p2wsh: i32,
    outputs_coinbase_p2tr: i32,
    outputs_coinbase_opreturn: i32,
    outputs_coinbase_unknown: i32,
}

/// Returns the total size of data pushed in an OP_RETURN script.
/// Only counts the actual payload bytes (PushBytes), excluding opcodes.
fn calculate_opreturn_data_size(script: &bitcoin::ScriptBuf) -> usize {
    if !script.is_op_return() {
        return 0;
    }

    let mut total = 0;
    for inst in script.instructions().flatten() {
        if let Instruction::PushBytes(bytes) = inst {
            total += bytes.len();
        }
    }
    total
}

impl OutputStats {
    pub fn from_block(block: &Block, date: String, tx_infos: &[TxInfo]) -> OutputStats {
        let height = block.height;
        let mut s = Self {
            height,
            date,
            ..Default::default()
        };

        let mut is_coinbase = true;
        for (tx, tx_info) in block.txdata.iter().zip(tx_infos.iter()) {
            if is_coinbase {
                s.outputs_coinbase += tx.output.len() as i32;
            }
            for (output_index, output) in tx_info.output_infos.iter().enumerate() {
                match output.out_type {
                    OutputType::P2pk => {
                        s.outputs_p2pk += 1;
                        s.outputs_p2pk_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_p2pk += 1;
                        }
                    }
                    OutputType::P2pkh => {
                        s.outputs_p2pkh += 1;
                        s.outputs_p2pkh_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_p2pkh += 1;
                        }
                    }
                    OutputType::P2wpkhV0 => {
                        s.outputs_p2wpkh += 1;
                        s.outputs_p2wpkh_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_p2wpkh += 1;
                        }
                    }
                    OutputType::P2ms => {
                        s.outputs_p2ms += 1;
                        s.outputs_p2ms_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_p2ms += 1;
                        }
                    }
                    OutputType::P2sh => {
                        s.outputs_p2sh += 1;
                        s.outputs_p2sh_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_p2sh += 1;
                        }
                    }
                    OutputType::P2wshV0 => {
                        s.outputs_p2wsh += 1;
                        s.outputs_p2wsh_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_p2wsh += 1;
                        }
                    }
                    OutputType::P2tr => {
                        s.outputs_p2tr += 1;
                        s.outputs_p2tr_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_p2tr += 1;
                        }
                    }
                    OutputType::P2a => {
                        s.outputs_p2a += 1;
                        s.outputs_p2a_amount += output.value.to_sat() as i64;

                        if output.value < bitcoin::Amount::from_sat(P2A_DUST_THRESHOLD) {
                            s.outputs_p2a_dust += 1;
                        }
                    }
                    OutputType::OpReturn(flavor) => {
                        s.outputs_opreturn += 1;
                        s.outputs_opreturn_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_opreturn += 1;
                        }

                        // Calculate OP_RETURN payload size (only counts PushBytes data)
                        let script = &tx.output[output_index].script_pub_key.script;
                        let data_size = calculate_opreturn_data_size(script);
                        s.outputs_opreturn_bytes += data_size as i64;

                        match flavor {
                            OpReturnFlavor::Runestone => s.outputs_opreturn_runestone += 1,
                            OpReturnFlavor::Omni => s.outputs_opreturn_omnilayer += 1,
                            OpReturnFlavor::StacksBlockCommit => {
                                s.outputs_opreturn_stacks_block_commit += 1
                            }
                            OpReturnFlavor::Bip47PaymentCode => {
                                s.outputs_opreturn_bip47_payment_code += 1
                            }
                            OpReturnFlavor::RSKBlock => {
                                s.outputs_opreturn_coinbase_rsk += if is_coinbase { 1 } else { 0 }
                            }
                            OpReturnFlavor::CoreDao => {
                                s.outputs_opreturn_coinbase_coredao +=
                                    if is_coinbase { 1 } else { 0 }
                            }
                            OpReturnFlavor::ExSat => {
                                s.outputs_opreturn_coinbase_exsat += if is_coinbase { 1 } else { 0 }
                            }
                            OpReturnFlavor::HathorNetwork => {
                                s.outputs_opreturn_coinbase_hathor +=
                                    if is_coinbase { 1 } else { 0 }
                            }
                            OpReturnFlavor::WitnessCommitment => {
                                s.outputs_opreturn_coinbase_witness_commitment +=
                                    if is_coinbase { 1 } else { 0 }
                            }
                            OpReturnFlavor::Len1Byte => (), // TODO: not implemented yet
                            OpReturnFlavor::Len20Byte => (), // TODO: not implemented yet
                            OpReturnFlavor::Len80Byte => (), // TODO: not implemented yet
                            OpReturnFlavor::Unspecified => (), // we don't know
                        }
                    }
                    OutputType::Unknown => {
                        s.outputs_unknown += 1;
                        s.outputs_unknown_amount += output.value.to_sat() as i64;
                        if is_coinbase {
                            s.outputs_coinbase_unknown += 1;
                        }
                    }
                }
            }
            is_coinbase = false;
        }
        s
    }
}

#[derive(Queryable, Selectable, Insertable, AsChangeset, Clone, Debug, PartialEq, Default)]
#[diesel(table_name = crate::schema::feerate_stats)]
#[diesel(primary_key(height))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct FeerateStats {
    height: i64,
    date: String,

    fee_min: i64,
    fee_5th_percentile: i64,
    fee_10th_percentile: i64,
    fee_25th_percentile: i64,
    fee_35th_percentile: i64,
    fee_50th_percentile: i64,
    fee_65th_percentile: i64,
    fee_75th_percentile: i64,
    fee_90th_percentile: i64,
    fee_95th_percentile: i64,
    fee_max: i64,
    fee_sum: i64,
    fee_avg: f32,
    size_min: i32,
    size_5th_percentile: i32,
    size_10th_percentile: i32,
    size_25th_percentile: i32,
    size_35th_percentile: i32,
    size_50th_percentile: i32,
    size_65th_percentile: i32,
    size_75th_percentile: i32,
    size_90th_percentile: i32,
    size_95th_percentile: i32,
    size_max: i32,
    size_avg: f32,
    size_sum: i64,
    feerate_min: f32,
    feerate_5th_percentile: f32,
    feerate_10th_percentile: f32,
    feerate_25th_percentile: f32,
    feerate_35th_percentile: f32,
    feerate_50th_percentile: f32,
    feerate_65th_percentile: f32,
    feerate_75th_percentile: f32,
    feerate_90th_percentile: f32,
    feerate_95th_percentile: f32,
    feerate_max: f32,
    feerate_avg: f32,
    feerate_package_min: f32,
    feerate_package_5th_percentile: f32,
    feerate_package_10th_percentile: f32,
    feerate_package_25th_percentile: f32,
    feerate_package_35th_percentile: f32,
    feerate_package_50th_percentile: f32,
    feerate_package_65th_percentile: f32,
    feerate_package_75th_percentile: f32,
    feerate_package_90th_percentile: f32,
    feerate_package_95th_percentile: f32,
    feerate_package_max: f32,
    feerate_package_avg: f32,
    // Added 2025-08-01:
    zero_fee_tx: i32,
    below_1_sat_vbyte: i32,
    // Fee band counts, added 2025-08-11
    feerate_1_2_sat_vbyte: i32,
    feerate_2_5_sat_vbyte: i32,
    feerate_5_10_sat_vbyte: i32,
    feerate_10_25_sat_vbyte: i32,
    feerate_25_50_sat_vbyte: i32,
    feerate_50_100_sat_vbyte: i32,
    feerate_100_250_sat_vbyte: i32,
    feerate_250_500_sat_vbyte: i32,
    feerate_500_1000_sat_vbyte: i32,
    feerate_1000_plus_sat_vbyte: i32,
}

/// helper function to treat f64::NAN values as 0. If we try to insert NANs into the database,
/// these will be treated as NULL, which collides with the NOT NULL constraints we have on some
/// tables
fn f64_nan_as_0(a: f64) -> f64 {
    if a.is_nan() {
        return 0f64;
    }
    a
}

impl FeerateStats {
    pub fn from_block(block: &Block, date: String, tx_infos: &[TxInfo]) -> FeerateStats {
        let num_tx_without_coinbase = block.txdata.len() - 1;

        let mut fees_sat = Vec::with_capacity(num_tx_without_coinbase);
        let mut sizes: Vec<u64> = Vec::with_capacity(num_tx_without_coinbase);
        let mut feerates = Vec::with_capacity(num_tx_without_coinbase);
        let mut zero_fee_tx = 0;
        let mut below_1_sat_vbyte = 0;
        // Fee band counters
        let mut feerate_1_2_sat_vbyte = 0;
        let mut feerate_2_5_sat_vbyte = 0;
        let mut feerate_5_10_sat_vbyte = 0;
        let mut feerate_10_25_sat_vbyte = 0;
        let mut feerate_25_50_sat_vbyte = 0;
        let mut feerate_50_100_sat_vbyte = 0;
        let mut feerate_100_250_sat_vbyte = 0;
        let mut feerate_250_500_sat_vbyte = 0;
        let mut feerate_500_1000_sat_vbyte = 0;
        let mut feerate_1000_plus_sat_vbyte = 0;

        let mut is_coinbase = true;
        for (tx, _) in block.txdata.iter().zip(tx_infos.iter()) {
            if is_coinbase {
                // We don't consider the coinbase in the feerate stats. It has a fee of 0.
                is_coinbase = false;
                continue;
            }
            let fee = tx.fee.unwrap_or_default();
            let feerate: f64 = fee.to_sat() as f64 / tx.vsize as f64;

            // Count transactions in fee rate bands
            match feerate {
                x if x < 1.0 => below_1_sat_vbyte += 1,
                1.0..2.0 => feerate_1_2_sat_vbyte += 1,
                2.0..5.0 => feerate_2_5_sat_vbyte += 1,
                5.0..10.0 => feerate_5_10_sat_vbyte += 1,
                10.0..25.0 => feerate_10_25_sat_vbyte += 1,
                25.0..50.0 => feerate_25_50_sat_vbyte += 1,
                50.0..100.0 => feerate_50_100_sat_vbyte += 1,
                100.0..250.0 => feerate_100_250_sat_vbyte += 1,
                250.0..500.0 => feerate_250_500_sat_vbyte += 1,
                500.0..1000.0 => feerate_500_1000_sat_vbyte += 1,
                _ => feerate_1000_plus_sat_vbyte += 1, // 1000 or more
            }

            // A transaction without a fee is treated as paying zero here, the
            // same way it is in the fee sum, the percentiles and the bands
            // above. Bitcoin Core reports a fee for every non-coinbase
            // transaction, so this only matters for malformed input.
            if fee == Amount::ZERO {
                zero_fee_tx += 1;
            }

            fees_sat.push(fee.to_sat());
            sizes.push(tx.size as u64);
            feerates.push(feerate);
        }

        let mut fees_data: Data<Vec<f64>> = Data::new(fees_sat.iter().map(|f| *f as f64).collect());
        let mut sizes_data: Data<Vec<f64>> = Data::new(sizes.iter().map(|f| *f as f64).collect());
        let mut feerates_data: Data<Vec<f64>> = Data::new(feerates.clone());

        let fee_sum: u64 = fees_sat.iter().sum();
        let fee_avg = match num_tx_without_coinbase {
            0 => 0.0f32,
            _ => fee_sum as f32 / num_tx_without_coinbase as f32,
        };

        let size_sum: u64 = sizes.iter().sum();
        let size_avg = match num_tx_without_coinbase {
            0 => 0.0f32,
            _ => size_sum as f32 / num_tx_without_coinbase as f32,
        };

        let feerate_sum: f64 = feerates.iter().sum();
        let feerate_avg = match num_tx_without_coinbase {
            0 => 0.0f32,
            _ => feerate_sum as f32 / num_tx_without_coinbase as f32,
        };

        FeerateStats {
            height: block.height,
            date,
            fee_min: *(fees_sat.iter().min().unwrap_or(&0)) as i64,
            fee_5th_percentile: fees_data.percentile(5) as i64,
            fee_10th_percentile: fees_data.percentile(10) as i64,
            fee_25th_percentile: fees_data.percentile(25) as i64,
            fee_35th_percentile: fees_data.percentile(35) as i64,
            fee_50th_percentile: fees_data.percentile(50) as i64,
            fee_65th_percentile: fees_data.percentile(65) as i64,
            fee_75th_percentile: fees_data.percentile(75) as i64,
            fee_90th_percentile: fees_data.percentile(90) as i64,
            fee_95th_percentile: fees_data.percentile(95) as i64,
            fee_max: *(fees_sat.iter().max().unwrap_or(&0)) as i64,
            fee_sum: fee_sum as i64,
            fee_avg,
            size_min: *(sizes.iter().min().unwrap_or(&0)) as i32,
            size_5th_percentile: sizes_data.percentile(5) as i32,
            size_10th_percentile: sizes_data.percentile(10) as i32,
            size_25th_percentile: sizes_data.percentile(25) as i32,
            size_35th_percentile: sizes_data.percentile(35) as i32,
            size_50th_percentile: sizes_data.percentile(50) as i32,
            size_65th_percentile: sizes_data.percentile(65) as i32,
            size_75th_percentile: sizes_data.percentile(75) as i32,
            size_90th_percentile: sizes_data.percentile(90) as i32,
            size_95th_percentile: sizes_data.percentile(95) as i32,
            size_max: *(sizes.iter().max().unwrap_or(&0)) as i32,
            size_avg,
            size_sum: size_sum as i64,
            feerate_min: *(feerates
                .iter()
                .filter(|x| !x.is_nan())
                .min_by(|a, b| a.partial_cmp(b).unwrap())
                .unwrap_or(&0.0)) as f32,
            feerate_5th_percentile: f64_nan_as_0(feerates_data.percentile(5)) as f32,
            feerate_10th_percentile: f64_nan_as_0(feerates_data.percentile(10)) as f32,
            feerate_25th_percentile: f64_nan_as_0(feerates_data.percentile(25)) as f32,
            feerate_35th_percentile: f64_nan_as_0(feerates_data.percentile(35)) as f32,
            feerate_50th_percentile: f64_nan_as_0(feerates_data.percentile(50)) as f32,
            feerate_65th_percentile: f64_nan_as_0(feerates_data.percentile(65)) as f32,
            feerate_75th_percentile: f64_nan_as_0(feerates_data.percentile(75)) as f32,
            feerate_90th_percentile: f64_nan_as_0(feerates_data.percentile(90)) as f32,
            feerate_95th_percentile: f64_nan_as_0(feerates_data.percentile(95)) as f32,
            feerate_max: *(feerates
                .iter()
                .filter(|x| !x.is_nan())
                .max_by(|a, b| a.partial_cmp(b).unwrap())
                .unwrap_or(&0.0)) as f32,
            feerate_avg,
            // TODO: Transaction package feerate stats are not yet implemented.
            feerate_package_min: 0.0f32,
            feerate_package_5th_percentile: 0.0f32,
            feerate_package_10th_percentile: 0.0f32,
            feerate_package_25th_percentile: 0.0f32,
            feerate_package_35th_percentile: 0.0f32,
            feerate_package_50th_percentile: 0.0f32,
            feerate_package_65th_percentile: 0.0f32,
            feerate_package_75th_percentile: 0.0f32,
            feerate_package_90th_percentile: 0.0f32,
            feerate_package_95th_percentile: 0.0f32,
            feerate_package_max: 0.0f32,
            feerate_package_avg: 0.0f32,
            zero_fee_tx,
            below_1_sat_vbyte,
            feerate_1_2_sat_vbyte,
            feerate_2_5_sat_vbyte,
            feerate_5_10_sat_vbyte,
            feerate_10_25_sat_vbyte,
            feerate_25_50_sat_vbyte,
            feerate_50_100_sat_vbyte,
            feerate_100_250_sat_vbyte,
            feerate_250_500_sat_vbyte,
            feerate_500_1000_sat_vbyte,
            feerate_1000_plus_sat_vbyte,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::rest::Block;
    use crate::stats::{
        BlockStats, FeerateStats, InputStats, OutputStats, ScriptStats, TxStats, STATS_VERSION,
    };
    use crate::Stats;
    use serde::Deserialize;
    use std::fs::File;
    use std::io::BufReader;

    // helper to make diffs in large Stats structs better visible
    fn diff_stats(got: &Stats, expected: &Stats) {
        let got_str = format!("{:#?}", got);
        let expected_str = format!("{:#?}", expected);
        assert_eq!(got_str.lines().count(), expected_str.lines().count());
        for (got_line, expected_line) in got_str.lines().zip(expected_str.lines()) {
            if got_line != expected_line {
                println!("Mismatch ⚠️");
                println!("Got:      {}", got_line);
                println!("Expected: {}", expected_line);
            }
        }
    }

    #[test]
    fn test_ephemeral_dust() {
        // potential false positives

        let stats_215049 = {
            let buffer = BufReader::new(File::open("./testdata/215049.json").unwrap());
            let mut de = serde_json::Deserializer::from_reader(buffer);
            let block = Block::deserialize(&mut de).expect("test block json to be valid");
            Stats::from_block(block).expect("testdata blocks should not error")
        };
        // https://mempool.space/tx/f415cbeb5abfd19758a79e984de8e9a1a15ec5cb3bb07f6c816edac13dfcd908#vout=0
        assert_eq!(stats_215049.tx.tx_spending_ephemeral_dust, 0);

        let stats_227154 = {
            let buffer = BufReader::new(File::open("./testdata/227154.json").unwrap());
            let mut de = serde_json::Deserializer::from_reader(buffer);
            let block = Block::deserialize(&mut de).expect("test block json to be valid");
            Stats::from_block(block).expect("testdata blocks should not error")
        };
        // https://mempool.space/tx/e36a2ff16b6b45e3cc873815f899a98b0e923d4d48901f4737c133dc5a740551#vout=1
        assert_eq!(stats_227154.tx.tx_spending_ephemeral_dust, 0);

        let stats_367843 = {
            let buffer = BufReader::new(File::open("./testdata/367843.json").unwrap());
            let mut de = serde_json::Deserializer::from_reader(buffer);
            let block = Block::deserialize(&mut de).expect("test block json to be valid");
            Stats::from_block(block).expect("testdata blocks should not error")
        };
        // https://mempool.space/tx/a842b87403e6d6ca1a9ea39b16d496ebeb6ab15b83acb619cc10daba08114029#vout=0
        assert_eq!(stats_367843.tx.tx_spending_ephemeral_dust, 0);

        // true positives

        let stats_920533 = {
            let buffer = BufReader::new(File::open("./testdata/920533.json").unwrap());
            let mut de = serde_json::Deserializer::from_reader(buffer);
            let block = Block::deserialize(&mut de).expect("test block json to be valid");
            Stats::from_block(block).expect("testdata blocks should not error")
        };
        // https://mempool.space/tx/c660274eea2851d78fc8beffc0a2ff5420599d371560fb6a46a8d0254fa8840d#vin=0
        assert_eq!(stats_920533.tx.tx_spending_ephemeral_dust, 1);

        let stats_913612 = {
            let buffer = BufReader::new(File::open("./testdata/913612.json").unwrap());
            let mut de = serde_json::Deserializer::from_reader(buffer);
            let block = Block::deserialize(&mut de).expect("test block json to be valid");
            Stats::from_block(block).expect("testdata blocks should not error")
        };
        // https://mempool.space/tx/f71f1aeee07e564195fbe643d77951a184747efa9e9d95ce56115478c1ed0323#vout=1
        // https://mempool.space/tx/6bc6b8bfe565cf40b6d2b9c50b31f5824d6e915eb9af1c533344aaeafe558e63#vout=1
        assert_eq!(stats_913612.tx.tx_spending_ephemeral_dust, 2);

        let stats_925262 = {
            let buffer = BufReader::new(File::open("./testdata/925262.json").unwrap());
            let mut de = serde_json::Deserializer::from_reader(buffer);
            let block = Block::deserialize(&mut de).expect("test block json to be valid");
            Stats::from_block(block).expect("testdata blocks should not error")
        };
        // https://mempool.space/tx/aef997c8b3b32d9244805ee99ba4dd6eb4808fe424c2c6da601934909bebda97#vout=1
        // https://mempool.space/tx/af99d2ff40bfef5fabeea2b64d3c84fe5e2ae2a13229fdd904f7520daaa9e92f#vout=1
        // https://mempool.space/tx/885234259164df14a1a110418a2246c80b6528af42779d3fe80da56dd7cd0a58#vout=1
        // https://mempool.space/tx/3aa339e620e0255f761216fdf207d8d18fd5d67696d6d87d25e377f32ac4fce9#vout=1
        // https://mempool.space/tx/35212b331df085522eceec0a5212d92db5f29f8e31db8ea393ace655d90e5edf#vout=1
        // https://mempool.space/tx/8de58c517db1542c5553c96fe1bdab8c08ceb76998cdfb388a4c61ccd1838122#vout=1
        assert_eq!(stats_925262.tx.tx_spending_ephemeral_dust, 6);
    }

    #[test]
    fn test_block_888395() {
        let buffer = BufReader::new(File::open("./testdata/888395.json").unwrap());
        let mut de = serde_json::Deserializer::from_reader(buffer);
        let block = Block::deserialize(&mut de).expect("test block json to be valid");
        let stats = Stats::from_block(block).expect("testdata blocks should not error");

        let expected_stats = Stats {
            block: BlockStats {
                stats_version: STATS_VERSION,
                height: 888395,
                date: "2025-03-18".to_string(),
                version: 0x24cda000,
                nonce: 0x03a672d8,
                bits: 0x17028281,
                difficulty: 112149504190349,
                log2_work: 78.67244,
                size: 1858801,
                stripped_size: 711367,
                vsize: 998170,
                weight: 3992902,
                empty: false,
                coinbase_output_amount: 313534642,
                coinbase_weight: 784,
                coinbase_locktime_set: true,
                coinbase_locktime_set_bip54: false,
                coinbase_unclaimed_sat: 0,
                transactions: 74,
                payments: 74,
                payments_segwit_spending_tx: 65,
                payments_taproot_spending_tx: 51,
                payments_signaling_explicit_rbf: 65,
                inputs: 17210,
                outputs: 114,
                // This block was mined by MaraPool which has the ID 140
                // https://github.com/bitcoin-data/mining-pools/blob/7eb988330043456189ba6d01fd32811a1f234f2a/pool-list.json#L1518
                pool_id: 140,
                hash: "00000000000000000000b28f0957fc6ea79c19a9debf98a23033009ef619bfd6"
                    .to_string(),
                sigops: 178,
            },
            tx: TxStats {
                height: 888395,
                date: "2025-03-18".to_string(),
                tx_version_1: 7,
                tx_version_2: 67,
                tx_version_3: 0,
                tx_version_unknown: 0,
                tx_output_amount: 654788354,
                tx_spending_segwit: 65,
                tx_spending_only_segwit: 65,
                tx_spending_only_legacy: 8,
                tx_spending_only_taproot: 51,
                tx_spending_segwit_and_legacy: 0,
                tx_spending_nested_segwit: 0,
                tx_spending_native_segwit: 65,
                tx_spending_taproot: 51,
                tx_bip69_compliant: 35,
                tx_signaling_explicit_rbf: 66,
                tx_1_input: 51,
                tx_1_output: 48,
                tx_1_input_1_output: 29,
                tx_1_input_2_output: 8,
                tx_spending_newly_created_utxos: 9,
                tx_spending_ephemeral_dust: 0,
                tx_inscriptions: 34,
                tx_timelock_height: 6,
                tx_timelock_timestamp: 1,
                tx_timelock_not_enforced: 1,
                tx_timelock_too_high: 0,
            },
            input: InputStats {
                height: 888395,
                date: "2025-03-18".to_string(),
                inputs_spending_legacy: 8,
                inputs_spending_segwit: 17201,
                inputs_spending_taproot: 17034,
                inputs_spending_nested_segwit: 0,
                inputs_spending_native_segwit: 17201,
                inputs_spending_multisig: 0,
                inputs_spending_p2ms_multisig: 0,
                inputs_spending_p2sh_multisig: 0,
                inputs_spending_nested_p2wsh_multisig: 0,
                inputs_spending_p2wsh_multisig: 0,
                inputs_p2pk: 0,
                inputs_p2pkh: 8,
                inputs_nested_p2wpkh: 0,
                inputs_p2wpkh: 166,
                inputs_p2ms: 0,
                inputs_p2sh: 0,
                inputs_nested_p2wsh: 0,
                inputs_p2wsh: 0,
                inputs_coinbase: 0,
                inputs_witness_coinbase: 1,
                inputs_p2tr_keypath: 17000,
                inputs_p2tr_scriptpath: 34,
                inputs_p2a: 1,
                inputs_p2a_dust: 0,
                inputs_unknown: 0,
                inputs_spend_in_same_block: 9,
                inputs_spending_prev_1_blocks: 15,
                inputs_spending_prev_6_blocks: 43,
                inputs_spending_prev_144_blocks: 43,
                inputs_spending_prev_2016_blocks: 17060,
                inputs_inscriptions: 34,
            },
            output: OutputStats {
                height: 888395,
                date: "2025-03-18".to_string(),
                outputs_p2pk: 0,
                outputs_p2pkh: 3,
                outputs_p2wpkh: 38,
                outputs_p2ms: 0,
                outputs_p2sh: 3,
                outputs_p2wsh: 0,
                outputs_opreturn: 15,
                outputs_p2tr: 54,
                outputs_p2a: 1,
                outputs_p2a_dust: 0,
                outputs_unknown: 0,
                outputs_p2pk_amount: 0,
                outputs_p2pkh_amount: 317791242,
                outputs_p2wpkh_amount: 326633717,
                outputs_p2ms_amount: 0,
                outputs_p2sh_amount: 12155,
                outputs_p2wsh_amount: 0,
                outputs_p2tr_amount: 10350490,
                outputs_p2a_amount: 750,
                outputs_opreturn_amount: 0,
                outputs_unknown_amount: 0,
                outputs_opreturn_bip47_payment_code: 0,
                outputs_opreturn_coinbase_coredao: 0,
                outputs_opreturn_coinbase_exsat: 0,
                outputs_opreturn_coinbase_hathor: 0,
                outputs_opreturn_coinbase_rsk: 0,
                outputs_opreturn_coinbase_witness_commitment: 1,
                outputs_opreturn_omnilayer: 0,
                outputs_opreturn_runestone: 13,
                outputs_opreturn_stacks_block_commit: 0,
                outputs_opreturn_bytes: 103,
                outputs_coinbase: 2,
                outputs_coinbase_p2pk: 0,
                outputs_coinbase_p2pkh: 1,
                outputs_coinbase_p2wpkh: 0,
                outputs_coinbase_p2ms: 0,
                outputs_coinbase_p2sh: 0,
                outputs_coinbase_p2wsh: 0,
                outputs_coinbase_p2tr: 0,
                outputs_coinbase_opreturn: 1,
                outputs_coinbase_unknown: 0,
            },
            script: ScriptStats {
                height: 888395,
                date: "2025-03-18".to_string(),
                pubkeys: 228,
                pubkeys_compressed: 228,
                pubkeys_uncompressed: 0,
                pubkeys_compressed_inputs: 174,
                pubkeys_uncompressed_inputs: 0,
                pubkeys_compressed_outputs: 54,
                pubkeys_uncompressed_outputs: 0,
                sigs_schnorr: 17034,
                sigs_ecdsa: 174,
                sigs_ecdsa_not_strict_der: 0,
                sigs_ecdsa_strict_der: 174,
                sigs_ecdsa_length_less_70byte: 0,
                sigs_ecdsa_length_70byte: 0,
                sigs_ecdsa_length_71byte: 93,
                sigs_ecdsa_length_72byte: 81,
                sigs_ecdsa_length_73byte: 0,
                sigs_ecdsa_length_74byte: 0,
                sigs_ecdsa_length_75byte_or_more: 0,
                sigs_ecdsa_low_r: 92,
                sigs_ecdsa_high_r: 82,
                sigs_ecdsa_low_s: 174,
                sigs_ecdsa_high_s: 0,
                sigs_ecdsa_high_rs: 0,
                sigs_ecdsa_low_rs: 92,
                sigs_ecdsa_low_r_high_s: 0,
                sigs_ecdsa_high_r_low_s: 82,
                sigs_sighashes: 174,
                sigs_sighash_all: 174,
                sigs_sighash_none: 0,
                sigs_sighash_single: 0,
                sigs_sighash_all_acp: 0,
                sigs_sighash_none_acp: 0,
                sigs_sighash_single_acp: 0,
            },
            feerate: FeerateStats {
                height: 888395,
                date: "2025-03-18".to_string(),
                fee_min: 142,
                fee_5th_percentile: 166,
                fee_10th_percentile: 166,
                fee_25th_percentile: 166,
                fee_35th_percentile: 191,
                fee_50th_percentile: 202,
                fee_65th_percentile: 361,
                fee_75th_percentile: 6197,
                fee_90th_percentile: 59271,
                fee_95th_percentile: 59271,
                fee_max: 59271,
                fee_sum: 1034642,
                fee_avg: 14173.178f32,
                size_min: 77,
                size_5th_percentile: 189,
                size_10th_percentile: 189,
                size_25th_percentile: 320,
                size_35th_percentile: 320,
                size_50th_percentile: 320,
                size_65th_percentile: 353,
                size_75th_percentile: 7801,
                size_90th_percentile: 107057,
                size_95th_percentile: 107057,
                size_max: 107057,
                size_avg: 25458.863,
                size_sum: 1858497,
                feerate_min: 1.0,
                feerate_5th_percentile: 1.010582f32,
                feerate_10th_percentile: 1.010582f32,
                feerate_25th_percentile: 1.0297971f32,
                feerate_35th_percentile: 1.0297971f32,
                feerate_50th_percentile: 1.0412371f32,
                feerate_65th_percentile: 1.0993377f32,
                feerate_75th_percentile: 1.0993377f32,
                feerate_90th_percentile: 2.0282176f32,
                feerate_95th_percentile: 3.5460992f32,
                feerate_max: 31.0f32,
                feerate_avg: 1.7306631f32,
                // TODO: Transaction package feerate stats are not yet implemented.
                feerate_package_min: 0.0f32,
                feerate_package_5th_percentile: 0.0f32,
                feerate_package_10th_percentile: 0.0f32,
                feerate_package_25th_percentile: 0.0f32,
                feerate_package_35th_percentile: 0.0f32,
                feerate_package_50th_percentile: 0.0f32,
                feerate_package_65th_percentile: 0.0f32,
                feerate_package_75th_percentile: 0.0f32,
                feerate_package_90th_percentile: 0.0f32,
                feerate_package_95th_percentile: 0.0f32,
                feerate_package_max: 0.0f32,
                feerate_package_avg: 0.0f32,

                below_1_sat_vbyte: 0,
                zero_fee_tx: 0,
                feerate_1_2_sat_vbyte: 66,
                feerate_2_5_sat_vbyte: 5,
                feerate_5_10_sat_vbyte: 1,
                feerate_10_25_sat_vbyte: 0,
                feerate_25_50_sat_vbyte: 1,
                feerate_50_100_sat_vbyte: 0,
                feerate_100_250_sat_vbyte: 0,
                feerate_250_500_sat_vbyte: 0,
                feerate_500_1000_sat_vbyte: 0,
                feerate_1000_plus_sat_vbyte: 0,
            },
        };

        diff_stats(&stats, &expected_stats);
        assert_eq!(stats, expected_stats, "see diff above");
    }

    #[test]
    fn test_block_739990() {
        let buffer = BufReader::new(File::open("./testdata/739990.json").unwrap());
        let mut de = serde_json::Deserializer::from_reader(buffer);
        let block = Block::deserialize(&mut de).expect("test block json to be valid");
        let stats = Stats::from_block(block).expect("testdata blocks should not error");

        let expected_stats = Stats {
            block: BlockStats {
                stats_version: STATS_VERSION,
                height: 739990,
                date: "2022-06-09".to_string(),
                version: 0x20000000,
                nonce: 0x33ca7510,
                bits: 0x17094b6a,
                difficulty: 30283293547736,
                log2_work: 76.78361,
                size: 536844,
                stripped_size: 225535,
                vsize: 303595,
                weight: 1213449,
                empty: false,
                coinbase_output_amount: 626983001,
                coinbase_weight: 1272,
                coinbase_locktime_set: false,
                coinbase_locktime_set_bip54: false,
                coinbase_unclaimed_sat: 0,
                transactions: 645,
                payments: 1406,
                payments_segwit_spending_tx: 1307,
                payments_taproot_spending_tx: 1,
                payments_signaling_explicit_rbf: 280,
                inputs: 2170,
                outputs: 1882,
                // This block was mined by Binance Pool which has the ID 123
                // https://github.com/bitcoin-data/mining-pools/blob/7eb988330043456189ba6d01fd32811a1f234f2a/pool-list.json#L1330C11-L1330C14
                pool_id: 123,
                hash: "000000000000000000056aa302bd92a1da4d6c996eee77ee790490c2d50c626e"
                    .to_string(),
                sigops: 4989,
            },
            tx: TxStats {
                height: 739990,
                date: "2022-06-09".to_string(),
                tx_version_1: 271,
                tx_version_2: 374,
                tx_version_3: 0,
                tx_version_unknown: 0,
                tx_output_amount: 125054585129,
                tx_spending_segwit: 562,
                tx_spending_only_segwit: 553,
                tx_spending_only_legacy: 82,
                tx_spending_only_taproot: 1,
                tx_spending_segwit_and_legacy: 9,
                tx_spending_nested_segwit: 126,
                tx_spending_native_segwit: 443,
                tx_spending_taproot: 1,
                tx_bip69_compliant: 391,
                tx_signaling_explicit_rbf: 210,
                tx_1_input: 499,
                tx_1_output: 177,
                tx_1_input_1_output: 112,
                tx_1_input_2_output: 339,
                tx_spending_newly_created_utxos: 110,
                tx_spending_ephemeral_dust: 0,
                tx_inscriptions: 0,
                tx_timelock_height: 209,
                tx_timelock_timestamp: 0,
                tx_timelock_not_enforced: 22,
                // three transactions have a locktime of 739990, which can only
                // be satisfied in a later block
                tx_timelock_too_high: 3,
            },
            input: InputStats {
                height: 739990,
                date: "2022-06-09".to_string(),
                inputs_spending_legacy: 239,
                inputs_spending_segwit: 1930,
                inputs_spending_taproot: 1,
                inputs_spending_nested_segwit: 1327,
                inputs_spending_native_segwit: 603,
                inputs_spending_multisig: 738,
                inputs_spending_p2ms_multisig: 0,
                inputs_spending_p2sh_multisig: 28,
                inputs_spending_nested_p2wsh_multisig: 672,
                inputs_spending_p2wsh_multisig: 38,
                inputs_p2pk: 0,
                inputs_p2pkh: 211,
                inputs_nested_p2wpkh: 654,
                inputs_p2wpkh: 557,
                inputs_p2ms: 0,
                inputs_p2sh: 28,
                inputs_nested_p2wsh: 673,
                inputs_p2wsh: 45,
                inputs_coinbase: 0,
                inputs_witness_coinbase: 1,
                inputs_p2tr_keypath: 1,
                inputs_p2tr_scriptpath: 0,
                inputs_p2a: 0,
                inputs_p2a_dust: 0,
                inputs_unknown: 0,
                inputs_spend_in_same_block: 110,
                inputs_spending_prev_1_blocks: 683,
                inputs_spending_prev_6_blocks: 818,
                inputs_spending_prev_144_blocks: 1557,
                inputs_spending_prev_2016_blocks: 2053,
                inputs_inscriptions: 0,
            },
            output: OutputStats {
                height: 739990,
                date: "2022-06-09".to_string(),
                outputs_p2pk: 0,
                outputs_p2pkh: 332,
                outputs_p2wpkh: 652,
                outputs_p2ms: 0,
                outputs_p2sh: 802,
                outputs_p2wsh: 76,
                outputs_opreturn: 13,
                outputs_p2tr: 7,
                outputs_p2a: 0,
                outputs_p2a_dust: 0,
                outputs_unknown: 0,
                outputs_p2pk_amount: 0,
                outputs_p2pkh_amount: 33803517254,
                outputs_p2wpkh_amount: 58286402491,
                outputs_p2ms_amount: 0,
                outputs_p2sh_amount: 21310299474,
                outputs_p2wsh_amount: 11638052422,
                outputs_p2tr_amount: 16313488,
                outputs_p2a_amount: 0,
                outputs_opreturn_amount: 0,
                outputs_unknown_amount: 0,
                outputs_opreturn_bip47_payment_code: 0,
                outputs_opreturn_coinbase_coredao: 0,
                outputs_opreturn_coinbase_exsat: 0,
                outputs_opreturn_coinbase_hathor: 0,
                outputs_opreturn_coinbase_rsk: 1,
                outputs_opreturn_coinbase_witness_commitment: 1,
                outputs_opreturn_omnilayer: 0,
                outputs_opreturn_runestone: 0,
                outputs_opreturn_stacks_block_commit: 6,
                outputs_opreturn_bytes: 799,
                outputs_coinbase: 4,
                outputs_coinbase_p2pk: 0,
                outputs_coinbase_p2pkh: 0,
                outputs_coinbase_p2wpkh: 0,
                outputs_coinbase_p2ms: 0,
                outputs_coinbase_p2sh: 1,
                outputs_coinbase_p2wsh: 0,
                outputs_coinbase_p2tr: 0,
                outputs_coinbase_opreturn: 3,
                outputs_coinbase_unknown: 0,
            },
            script: ScriptStats {
                height: 739990,
                date: "2022-06-09".to_string(),
                pubkeys: 3621,
                pubkeys_compressed: 3618,
                pubkeys_uncompressed: 3,
                pubkeys_compressed_inputs: 3611,
                pubkeys_uncompressed_inputs: 3,
                pubkeys_compressed_outputs: 7,
                pubkeys_uncompressed_outputs: 0,
                sigs_schnorr: 1,
                sigs_ecdsa: 2912,
                sigs_ecdsa_not_strict_der: 0,
                sigs_ecdsa_strict_der: 2912,
                sigs_ecdsa_length_less_70byte: 0,
                sigs_ecdsa_length_70byte: 7,
                sigs_ecdsa_length_71byte: 2060,
                sigs_ecdsa_length_72byte: 845,
                sigs_ecdsa_length_73byte: 0,
                sigs_ecdsa_length_74byte: 0,
                sigs_ecdsa_length_75byte_or_more: 0,
                sigs_ecdsa_low_r: 2066,
                sigs_ecdsa_high_r: 846,
                sigs_ecdsa_low_s: 2912,
                sigs_ecdsa_high_s: 0,
                sigs_ecdsa_high_rs: 0,
                sigs_ecdsa_low_rs: 2066,
                sigs_ecdsa_low_r_high_s: 0,
                sigs_ecdsa_high_r_low_s: 846,
                sigs_sighashes: 2912,
                sigs_sighash_all: 2910,
                sigs_sighash_none: 0,
                sigs_sighash_single: 0,
                sigs_sighash_all_acp: 2,
                sigs_sighash_none_acp: 0,
                sigs_sighash_single_acp: 0,
            },
            feerate: FeerateStats {
                height: 739990,
                date: "2022-06-09".to_string(),
                fee_min: 122,
                fee_5th_percentile: 250,
                fee_10th_percentile: 285,
                fee_25th_percentile: 380,
                fee_35th_percentile: 617,
                fee_50th_percentile: 1017,
                fee_65th_percentile: 1425,
                fee_75th_percentile: 2158,
                fee_90th_percentile: 5225,
                fee_95th_percentile: 10710,
                fee_max: 283020,
                fee_sum: 1983001,
                fee_avg: 3079.194f32,
                size_min: 188,
                size_5th_percentile: 192,
                size_10th_percentile: 194,
                size_25th_percentile: 223,
                size_35th_percentile: 223,
                size_50th_percentile: 225,
                size_65th_percentile: 340,
                size_75th_percentile: 372,
                size_90th_percentile: 631,
                size_95th_percentile: 1105,
                size_max: 65782,
                size_avg: 832.9441,
                size_sum: 536416,
                feerate_min: 1.0f32,
                feerate_5th_percentile: 1.2539445f32,
                feerate_10th_percentile: 2.006713f32,
                feerate_25th_percentile: 2.0300858f32,
                feerate_35th_percentile: 3.0f32,
                feerate_50th_percentile: 5.9503546f32,
                feerate_65th_percentile: 8.430503f32,
                feerate_75th_percentile: 9.073471f32,
                feerate_90th_percentile: 18.744535f32,
                feerate_95th_percentile: 26.2769f32,
                feerate_max: 233.64487f32,
                feerate_avg: 10.158637f32,
                // TODO: Transaction package feerate stats are not yet implemented.
                feerate_package_min: 0.0f32,
                feerate_package_5th_percentile: 0.0f32,
                feerate_package_10th_percentile: 0.0f32,
                feerate_package_25th_percentile: 0.0f32,
                feerate_package_35th_percentile: 0.0f32,
                feerate_package_50th_percentile: 0.0f32,
                feerate_package_65th_percentile: 0.0f32,
                feerate_package_75th_percentile: 0.0f32,
                feerate_package_90th_percentile: 0.0f32,
                feerate_package_95th_percentile: 0.0f32,
                feerate_package_max: 0.0f32,
                feerate_package_avg: 0.0f32,

                below_1_sat_vbyte: 0,
                zero_fee_tx: 0,
                feerate_1_2_sat_vbyte: 48,
                feerate_2_5_sat_vbyte: 247,
                feerate_5_10_sat_vbyte: 202,
                feerate_10_25_sat_vbyte: 110,
                feerate_25_50_sat_vbyte: 21,
                feerate_50_100_sat_vbyte: 6,
                feerate_100_250_sat_vbyte: 10,
                feerate_250_500_sat_vbyte: 0,
                feerate_500_1000_sat_vbyte: 0,
                feerate_1000_plus_sat_vbyte: 0,
            },
        };

        diff_stats(&stats, &expected_stats);
        assert_eq!(stats, expected_stats, "see diff above");
    }

    #[test]
    fn test_block_361582() {
        let buffer = BufReader::new(File::open("./testdata/361582.json").unwrap());
        let mut de = serde_json::Deserializer::from_reader(buffer);
        let block = Block::deserialize(&mut de).expect("test block json to be valid");
        let stats = Stats::from_block(block).expect("testdata blocks should not error");

        let expected_stats = Stats {
            block: BlockStats {
                stats_version: STATS_VERSION,
                height: 361582,
                date: "2015-06-19".to_string(),
                version: 2,
                nonce: 0x444386f8,
                bits: 0x18162043,
                difficulty: 49692386354,
                log2_work: 67.532326,
                size: 163491,
                stripped_size: 163491,
                vsize: 163408,
                weight: 653964,
                empty: false,
                coinbase_output_amount: 2503687509,
                coinbase_weight: 408,
                coinbase_locktime_set: false,
                coinbase_locktime_set_bip54: false,
                coinbase_unclaimed_sat: 0,
                transactions: 277,
                payments: 345,
                payments_segwit_spending_tx: 0,
                payments_taproot_spending_tx: 0,
                payments_signaling_explicit_rbf: 0,
                inputs: 919,
                outputs: 591,
                // This block was mined by MegaBigPower which has the ID 39
                // https://github.com/bitcoin-data/mining-pools/blob/7eb988330043456189ba6d01fd32811a1f234f2a/pool-list.json#L388-L401
                pool_id: 39,
                hash: "0000000000000000070a2bb3b92c20d5c2c971e6e1a7abe55cdbbe6a2dd9a5ad"
                    .to_string(),
                sigops: 2464,
            },
            tx: TxStats {
                height: 361582,
                date: "2015-06-19".to_string(),
                tx_version_1: 277,
                tx_version_2: 0,
                tx_version_3: 0,
                tx_version_unknown: 0,
                tx_output_amount: 305829530827,
                tx_spending_segwit: 0,
                tx_spending_only_segwit: 0,
                tx_spending_only_legacy: 276,
                tx_spending_only_taproot: 0,
                tx_spending_segwit_and_legacy: 0,
                tx_spending_nested_segwit: 0,
                tx_spending_native_segwit: 0,
                tx_spending_taproot: 0,
                tx_bip69_compliant: 116,
                tx_signaling_explicit_rbf: 0,
                tx_1_input: 146,
                tx_1_output: 31,
                tx_1_input_1_output: 16,
                tx_1_input_2_output: 125,
                tx_spending_newly_created_utxos: 45,
                tx_spending_ephemeral_dust: 0,
                tx_inscriptions: 0,
                tx_timelock_height: 1,
                tx_timelock_timestamp: 0,
                tx_timelock_not_enforced: 0,
                tx_timelock_too_high: 0,
            },
            input: InputStats {
                height: 361582,
                date: "2015-06-19".to_string(),
                inputs_spending_legacy: 918,
                inputs_spending_segwit: 0,
                inputs_spending_taproot: 0,
                inputs_spending_nested_segwit: 0,
                inputs_spending_native_segwit: 0,
                inputs_spending_multisig: 19,
                inputs_spending_p2ms_multisig: 0,
                inputs_spending_p2sh_multisig: 19,
                inputs_spending_nested_p2wsh_multisig: 0,
                inputs_spending_p2wsh_multisig: 0,
                inputs_p2pk: 0,
                inputs_p2pkh: 898,
                inputs_nested_p2wpkh: 0,
                inputs_p2wpkh: 0,
                inputs_p2ms: 0,
                inputs_p2sh: 20,
                inputs_nested_p2wsh: 0,
                inputs_p2wsh: 0,
                inputs_coinbase: 1,
                inputs_witness_coinbase: 0,
                inputs_p2tr_keypath: 0,
                inputs_p2tr_scriptpath: 0,
                inputs_p2a: 0,
                inputs_p2a_dust: 0,
                inputs_unknown: 0,
                inputs_spend_in_same_block: 52,
                inputs_spending_prev_1_blocks: 158,
                inputs_spending_prev_6_blocks: 229,
                inputs_spending_prev_144_blocks: 426,
                inputs_spending_prev_2016_blocks: 654,
                inputs_inscriptions: 0,
            },
            output: OutputStats {
                height: 361582,
                date: "2015-06-19".to_string(),
                outputs_p2pk: 0,
                outputs_p2pkh: 568,
                outputs_p2wpkh: 0,
                outputs_p2ms: 0,
                outputs_p2sh: 23,
                outputs_p2wsh: 0,
                outputs_opreturn: 0,
                outputs_p2tr: 0,
                outputs_p2a: 0,
                outputs_p2a_dust: 0,
                outputs_unknown: 0,
                outputs_p2pk_amount: 0,
                outputs_p2pkh_amount: 240283730043,
                outputs_p2wpkh_amount: 0,
                outputs_p2ms_amount: 0,
                outputs_p2sh_amount: 65545800784,
                outputs_p2wsh_amount: 0,
                outputs_p2tr_amount: 0,
                outputs_p2a_amount: 0,
                outputs_opreturn_amount: 0,
                outputs_unknown_amount: 0,
                outputs_opreturn_bip47_payment_code: 0,
                outputs_opreturn_coinbase_coredao: 0,
                outputs_opreturn_coinbase_exsat: 0,
                outputs_opreturn_coinbase_hathor: 0,
                outputs_opreturn_coinbase_rsk: 0,
                outputs_opreturn_coinbase_witness_commitment: 0,
                outputs_opreturn_omnilayer: 0,
                outputs_opreturn_runestone: 0,
                outputs_opreturn_stacks_block_commit: 0,
                outputs_opreturn_bytes: 0,
                outputs_coinbase: 1,
                outputs_coinbase_p2pk: 0,
                outputs_coinbase_p2pkh: 1,
                outputs_coinbase_p2wpkh: 0,
                outputs_coinbase_p2ms: 0,
                outputs_coinbase_p2sh: 0,
                outputs_coinbase_p2wsh: 0,
                outputs_coinbase_p2tr: 0,
                outputs_coinbase_opreturn: 0,
                outputs_coinbase_unknown: 0,
            },
            script: ScriptStats {
                height: 361582,
                date: "2015-06-19".to_string(),
                pubkeys: 946,
                pubkeys_compressed: 860,
                pubkeys_uncompressed: 86,
                pubkeys_compressed_inputs: 860,
                pubkeys_uncompressed_inputs: 86,
                pubkeys_compressed_outputs: 0,
                pubkeys_uncompressed_outputs: 0,
                sigs_schnorr: 0,
                sigs_ecdsa: 935,
                sigs_ecdsa_not_strict_der: 0,
                sigs_ecdsa_strict_der: 935,
                sigs_ecdsa_length_less_70byte: 0,
                sigs_ecdsa_length_70byte: 3,
                sigs_ecdsa_length_71byte: 438,
                sigs_ecdsa_length_72byte: 451,
                sigs_ecdsa_length_73byte: 43,
                sigs_ecdsa_length_74byte: 0,
                sigs_ecdsa_length_75byte_or_more: 0,
                sigs_ecdsa_low_r: 470,
                sigs_ecdsa_high_r: 465,
                sigs_ecdsa_low_s: 862,
                sigs_ecdsa_high_s: 73,
                sigs_ecdsa_high_rs: 43,
                sigs_ecdsa_low_rs: 440,
                sigs_ecdsa_low_r_high_s: 30,
                sigs_ecdsa_high_r_low_s: 422,
                sigs_sighashes: 935,
                sigs_sighash_all: 935,
                sigs_sighash_none: 0,
                sigs_sighash_single: 0,
                sigs_sighash_all_acp: 0,
                sigs_sighash_none_acp: 0,
                sigs_sighash_single_acp: 0,
            },
            feerate: FeerateStats {
                height: 361582,
                date: "2015-06-19".to_string(),
                fee_min: 242,
                fee_5th_percentile: 10000,
                fee_10th_percentile: 10000,
                fee_25th_percentile: 10000,
                fee_35th_percentile: 10000,
                fee_50th_percentile: 10000,
                fee_65th_percentile: 10000,
                fee_75th_percentile: 10000,
                fee_90th_percentile: 12723,
                fee_95th_percentile: 29414,
                fee_max: 180221,
                fee_sum: 3687509,
                fee_avg: 13360.54f32,
                size_min: 87,
                size_5th_percentile: 223,
                size_10th_percentile: 225,
                size_25th_percentile: 226,
                size_35th_percentile: 226,
                size_50th_percentile: 337,
                size_65th_percentile: 374,
                size_75th_percentile: 409,
                size_90th_percentile: 737,
                size_95th_percentile: 943,
                size_max: 52545,
                size_avg: 591.6884,
                size_sum: 163306,
                feerate_min: 1.00492,
                feerate_5th_percentile: 10.435551f32,
                feerate_10th_percentile: 13.185673f32,
                feerate_25th_percentile: 22.883295f32,
                feerate_35th_percentile: 26.741552f32,
                feerate_50th_percentile: 29.674635f32,
                feerate_65th_percentile: 44.247787f32,
                feerate_75th_percentile: 44.444443f32,
                feerate_90th_percentile: 44.873833f32,
                feerate_95th_percentile: 64.15262f32,
                feerate_max: 444.44446f32,
                feerate_avg: 40.540836f32,
                // TODO: Transaction package feerate stats are not yet implemented.
                feerate_package_min: 0.0f32,
                feerate_package_5th_percentile: 0.0f32,
                feerate_package_10th_percentile: 0.0f32,
                feerate_package_25th_percentile: 0.0f32,
                feerate_package_35th_percentile: 0.0f32,
                feerate_package_50th_percentile: 0.0f32,
                feerate_package_65th_percentile: 0.0f32,
                feerate_package_75th_percentile: 0.0f32,
                feerate_package_90th_percentile: 0.0f32,
                feerate_package_95th_percentile: 0.0f32,
                feerate_package_max: 0.0f32,
                feerate_package_avg: 0.0f32,

                below_1_sat_vbyte: 0,
                zero_fee_tx: 0,
                feerate_1_2_sat_vbyte: 5,
                feerate_2_5_sat_vbyte: 5,
                feerate_5_10_sat_vbyte: 3,
                feerate_10_25_sat_vbyte: 69,
                feerate_25_50_sat_vbyte: 170,
                feerate_50_100_sat_vbyte: 15,
                feerate_100_250_sat_vbyte: 4,
                feerate_250_500_sat_vbyte: 5,
                feerate_500_1000_sat_vbyte: 0,
                feerate_1000_plus_sat_vbyte: 0,
            },
        };

        diff_stats(&stats, &expected_stats);
        assert_eq!(stats, expected_stats, "see diff above");
    }

    // ---------------------------------------------------------------------
    // Helpers for building blocks from scratch.
    //
    // The stats mix fields that Bitcoin Core reports in the block JSON (`fee`,
    // `vsize`, the prevouts, ...) with fields read from the raw transaction, so
    // a test block is always built from a real `bitcoin::Transaction` that is
    // then wrapped into the `rest::Transaction` Core would hand us for it.
    // ---------------------------------------------------------------------

    use bitcoin::hashes::Hash;
    use bitcoin::{
        absolute::LockTime, block, transaction, Amount, BlockHash, OutPoint, ScriptBuf, Sequence,
        Txid, Weight, Witness,
    };
    use bitcoin_pool_identification::Pool;
    use rawtx_rs::tx::TxInfo;

    use crate::rest::{
        Input, Output, Prevout, PrevoutScriptPubKey, ScriptPubKey, ScriptPubkeyType,
        Transaction as RestTx,
    };

    type BtcTx = bitcoin::Transaction;

    /// The decoded transactions and their `TxInfo`s, prepared by the same code
    /// `Stats::from_block` uses for the individual `from_block` functions.
    fn decode(block: &Block) -> (Vec<TxInfo>, Vec<BtcTx>) {
        let (tx_infos, txns, _sigops) =
            super::decode_transactions(block).expect("the transactions to decode");
        (tx_infos, txns)
    }

    fn block_stats(block: &Block) -> BlockStats {
        block_stats_with(block, 0, &[])
    }

    fn block_stats_with(block: &Block, sigops: usize, pools: &[Pool]) -> BlockStats {
        let (tx_infos, _) = decode(block);
        BlockStats::from_block(block, "date".to_string(), &tx_infos, sigops, pools)
            .expect("block stats to be computed")
    }

    /// A P2WPKH output script. Its dust threshold is 294 sat.
    fn p2wpkh_script(byte: u8) -> ScriptBuf {
        let mut v = vec![0x00, 0x14];
        v.extend([byte; 20]);
        ScriptBuf::from_bytes(v)
    }

    /// A coinbase transaction paying to `outputs`.
    fn coinbase_tx(outputs: &[(u64, ScriptBuf)], lock_time: u32, sequence: Sequence) -> BtcTx {
        BtcTx {
            version: transaction::Version::ONE,
            lock_time: LockTime::from_consensus(lock_time),
            input: vec![bitcoin::TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::from_bytes(vec![0x51, 0x51]),
                sequence,
                witness: Witness::new(),
            }],
            output: outputs
                .iter()
                .map(|(value, script)| bitcoin::TxOut {
                    value: Amount::from_sat(*value),
                    script_pubkey: script.clone(),
                })
                .collect(),
        }
    }

    /// A coinbase transaction claiming `value_sat` in a single output.
    fn simple_coinbase(value_sat: u64) -> RestTx {
        rest_tx(
            &coinbase_tx(&[(value_sat, p2wpkh_script(0x00))], 0, Sequence::MAX),
            None,
            vec![None],
        )
    }

    /// A transaction spending `inputs` and creating `outputs`. The inputs have
    /// an empty script_sig and no witness.
    fn spending_tx(
        version: i32,
        lock_time: u32,
        inputs: &[(OutPoint, Sequence)],
        outputs: &[(u64, ScriptBuf)],
    ) -> BtcTx {
        BtcTx {
            version: transaction::Version(version),
            lock_time: LockTime::from_consensus(lock_time),
            input: inputs
                .iter()
                .map(|(outpoint, sequence)| bitcoin::TxIn {
                    previous_output: *outpoint,
                    script_sig: ScriptBuf::new(),
                    sequence: *sequence,
                    witness: Witness::new(),
                })
                .collect(),
            output: outputs
                .iter()
                .map(|(value, script)| bitcoin::TxOut {
                    value: Amount::from_sat(*value),
                    script_pubkey: script.clone(),
                })
                .collect(),
        }
    }

    fn prevout(height: i64, value_sat: u64, type_: ScriptPubkeyType) -> Prevout {
        Prevout {
            height,
            value: Amount::from_sat(value_sat),
            script_pub_key: PrevoutScriptPubKey { type_ },
        }
    }

    /// Wraps a `bitcoin::Transaction` into the `rest::Transaction` that Bitcoin
    /// Core would hand us for it. `prevouts` holds one entry per input; a
    /// coinbase input gets `None`.
    fn rest_tx(tx: &BtcTx, fee: Option<Amount>, prevouts: Vec<Option<Prevout>>) -> RestTx {
        assert_eq!(prevouts.len(), tx.input.len());
        RestTx {
            raw: bitcoin::consensus::serialize(tx),
            txid: tx.compute_txid(),
            size: tx.total_size() as u32,
            vsize: tx.vsize() as u32,
            version: tx.version.0 as u32,
            fee,
            lock_time: tx.lock_time,
            input: tx
                .input
                .iter()
                .zip(prevouts)
                .map(|(input, prevout)| {
                    let is_coinbase = input.previous_output.is_null();
                    Input {
                        sequence: input.sequence,
                        coinbase: is_coinbase.then(|| input.script_sig.to_bytes()),
                        txid: (!is_coinbase).then_some(input.previous_output.txid),
                        vout: (!is_coinbase).then_some(input.previous_output.vout),
                        prevout,
                    }
                })
                .collect(),
            output: tx
                .output
                .iter()
                .enumerate()
                .map(|(n, output)| Output {
                    value: output.value,
                    n: n as u32,
                    script_pub_key: ScriptPubKey {
                        script: output.script_pubkey.clone(),
                        type_: ScriptPubkeyType::Nonstandard,
                    },
                })
                .collect(),
        }
    }

    /// A block with a made up header (the one of block 361582) and the given
    /// transactions.
    ///
    /// Its `size`, `stripped_size` and `weight` are rough sums over the
    /// transactions, not what Bitcoin Core would report, so don't assert on
    /// them.
    fn synthetic_block(height: i64, txdata: Vec<RestTx>) -> Block {
        Block {
            hash: BlockHash::all_zeros(),
            size: txdata.iter().map(|tx| tx.size as i64).sum(),
            stripped_size: txdata.iter().map(|tx| tx.size as i64).sum(),
            weight: Weight::from_vb(txdata.iter().map(|tx| tx.vsize as u64).sum()).unwrap(),
            height,
            version: block::Version::from_consensus(2),
            txdata,
            time: 1434694400,
            nonce: 0,
            bits: "18162043".to_string(),
        }
    }

    /// A txid that is not used by anything else in a test block.
    fn fake_txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    // ---------------------------------------------------------------------
    // BlockStats
    // ---------------------------------------------------------------------

    /// A block at `height` whose coinbase claims `claimed_sat` and that
    /// contains one transaction paying `fee_sat`.
    fn block_claiming(height: i64, claimed_sat: u64, fee_sat: u64) -> Block {
        let spend = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &[(1_000, p2wpkh_script(2))],
        );
        synthetic_block(
            height,
            vec![
                simple_coinbase(claimed_sat),
                rest_tx(
                    &spend,
                    Some(Amount::from_sat(fee_sat)),
                    vec![Some(prevout(
                        height - 1,
                        1_000 + fee_sat,
                        ScriptPubkeyType::Witness_v0_KeyHash,
                    ))],
                ),
            ],
        )
    }

    #[test]
    fn coinbase_unclaimed_sat_is_zero_when_the_whole_reward_is_claimed() {
        let block = block_claiming(100_000, 5_000_000_000 + 1_234, 1_234);
        assert_eq!(block_stats(&block).coinbase_unclaimed_sat, 0);
    }

    #[test]
    fn coinbase_unclaimed_sat_is_the_part_of_the_reward_the_miner_left_behind() {
        let block = block_claiming(100_000, 5_000_000_000, 1_234);
        assert_eq!(block_stats(&block).coinbase_unclaimed_sat, 1_234);
    }

    #[test]
    fn coinbase_unclaimed_sat_is_zero_when_the_miner_claims_too_much() {
        // Such a block would be invalid, but the stats must not underflow.
        let block = block_claiming(100_000, 6_000_000_000, 1_234);
        assert_eq!(block_stats(&block).coinbase_unclaimed_sat, 0);
    }

    #[test]
    fn coinbase_subsidy_halves_every_210000_blocks() {
        // With a coinbase claiming nothing, the unclaimed amount is the subsidy.
        for (height, subsidy) in [
            (0, 5_000_000_000),
            (209_999, 5_000_000_000),
            (210_000, 2_500_000_000),
            (419_999, 2_500_000_000),
            (420_000, 1_250_000_000),
            (630_000, 625_000_000),
            (840_000, 312_500_000),
        ] {
            let block = synthetic_block(height, vec![simple_coinbase(0)]);
            assert_eq!(
                block_stats(&block).coinbase_unclaimed_sat,
                subsidy,
                "wrong subsidy at height {}",
                height
            );
        }
    }

    #[test]
    fn coinbase_locktime_set_is_false_without_a_locktime() {
        let coinbase = coinbase_tx(&[(1, p2wpkh_script(0))], 0, Sequence::MAX);
        let block = synthetic_block(800_000, vec![rest_tx(&coinbase, None, vec![None])]);
        assert!(!block_stats(&block).coinbase_locktime_set);
    }

    #[test]
    fn coinbase_locktime_set_is_true_with_a_locktime() {
        let coinbase = coinbase_tx(&[(1, p2wpkh_script(0))], 799_999, Sequence::MAX);
        let block = synthetic_block(800_000, vec![rest_tx(&coinbase, None, vec![None])]);
        assert!(block_stats(&block).coinbase_locktime_set);
    }

    #[test]
    fn coinbase_locktime_is_bip54_with_the_previous_height_and_a_non_final_sequence() {
        let coinbase = coinbase_tx(
            &[(1, p2wpkh_script(0))],
            799_999,
            Sequence::from_consensus(0),
        );
        let block = synthetic_block(800_000, vec![rest_tx(&coinbase, None, vec![None])]);
        assert!(block_stats(&block).coinbase_locktime_set_bip54);
    }

    #[test]
    fn coinbase_locktime_is_not_bip54_with_a_final_sequence() {
        let coinbase = coinbase_tx(&[(1, p2wpkh_script(0))], 799_999, Sequence::MAX);
        let block = synthetic_block(800_000, vec![rest_tx(&coinbase, None, vec![None])]);
        assert!(!block_stats(&block).coinbase_locktime_set_bip54);
    }

    #[test]
    fn coinbase_locktime_is_not_bip54_with_the_wrong_height() {
        for lock_time in [799_998, 800_000] {
            let coinbase = coinbase_tx(
                &[(1, p2wpkh_script(0))],
                lock_time,
                Sequence::from_consensus(0),
            );
            let block = synthetic_block(800_000, vec![rest_tx(&coinbase, None, vec![None])]);
            assert!(
                !block_stats(&block).coinbase_locktime_set_bip54,
                "locktime {} should not count as a BIP54 locktime",
                lock_time
            );
        }
    }

    #[test]
    fn a_block_with_only_a_coinbase_is_empty() {
        let block = synthetic_block(100_000, vec![simple_coinbase(1)]);
        assert!(block_stats(&block).empty);
    }

    #[test]
    fn a_block_with_a_second_transaction_is_not_empty() {
        let block = block_claiming(100_000, 1, 0);
        assert!(!block_stats(&block).empty);
    }

    #[test]
    fn block_vsize_is_the_sum_of_the_transaction_vsizes() {
        let mut block = block_claiming(100_000, 1, 0);
        block.txdata[0].vsize = 123;
        block.txdata[1].vsize = 456;
        assert_eq!(block_stats(&block).vsize, 579);
    }

    #[test]
    fn block_bits_difficulty_and_work_come_from_the_header() {
        // The lowest difficulty there is: the target of 0x1d00ffff is the
        // difficulty 1 target, and the work of a block is
        // 2^256 / (target + 1) = 0x100010001, just above 2^32.
        let mut block = synthetic_block(1, vec![simple_coinbase(1)]);
        block.bits = "1d00ffff".to_string();
        let stats = block_stats(&block);
        assert_eq!(stats.bits, 0x1d00ffff);
        assert_eq!(stats.difficulty, 1);
        assert!(
            (stats.log2_work - 32.0).abs() < 0.001,
            "log2_work is {}",
            stats.log2_work
        );
    }

    #[test]
    fn pool_id_is_zero_when_the_pool_is_unknown() {
        // a coinbase without any of the tags or payout addresses the pool
        // identification knows about
        let block = synthetic_block(800_000, vec![simple_coinbase(1)]);
        let pools = bitcoin_pool_identification::default_data(bitcoin::Network::Bitcoin);
        assert_eq!(block_stats_with(&block, 0, &pools).pool_id, 0);
    }

    #[test]
    fn block_sigops_are_the_count_handed_in() {
        let block = synthetic_block(800_000, vec![simple_coinbase(1)]);
        assert_eq!(block_stats_with(&block, 4_711, &[]).sigops, 4_711);
    }

    // ---------------------------------------------------------------------
    // TxStats: versions and transaction shape
    // ---------------------------------------------------------------------

    fn tx_stats(block: &Block) -> TxStats {
        let (tx_infos, txns) = decode(block);
        TxStats::from_block(block, "date".to_string(), &tx_infos, &txns)
    }

    /// A transaction spending one made up output, with `version`, `lock_time`
    /// and `sequence` as given.
    fn simple_spend(version: i32, lock_time: u32, sequence: Sequence, nth: u8) -> RestTx {
        let tx = spending_tx(
            version,
            lock_time,
            &[(OutPoint::new(fake_txid(nth), 0), sequence)],
            &[(10_000, p2wpkh_script(nth))],
        );
        rest_tx(
            &tx,
            Some(Amount::from_sat(1_000)),
            vec![Some(prevout(
                1,
                11_000,
                ScriptPubkeyType::Witness_v0_KeyHash,
            ))],
        )
    }

    #[test]
    fn transactions_are_counted_per_version() {
        let block = synthetic_block(
            100_000,
            vec![
                // the coinbase is a version 1 transaction
                simple_coinbase(1),
                simple_spend(1, 0, Sequence::MAX, 1),
                simple_spend(2, 0, Sequence::MAX, 2),
                simple_spend(3, 0, Sequence::MAX, 3),
                simple_spend(4, 0, Sequence::MAX, 4),
            ],
        );
        let stats = tx_stats(&block);
        assert_eq!(stats.tx_version_1, 2);
        assert_eq!(stats.tx_version_2, 1);
        assert_eq!(stats.tx_version_3, 1);
        assert_eq!(stats.tx_version_unknown, 1);
    }

    #[test]
    fn transactions_are_counted_by_their_number_of_inputs_and_outputs() {
        let one_in_two_out = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(2), 0), Sequence::MAX)],
            &[(1_000, p2wpkh_script(1)), (1_000, p2wpkh_script(2))],
        );
        let one_in_three_out = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(3), 0), Sequence::MAX)],
            &[
                (1_000, p2wpkh_script(1)),
                (1_000, p2wpkh_script(2)),
                (1_000, p2wpkh_script(3)),
            ],
        );
        let two_in_one_out = spending_tx(
            2,
            0,
            &[
                (OutPoint::new(fake_txid(4), 0), Sequence::MAX),
                (OutPoint::new(fake_txid(5), 0), Sequence::MAX),
            ],
            &[(1_000, p2wpkh_script(1))],
        );
        let fee = Some(Amount::from_sat(1_000));
        let block = synthetic_block(
            100_000,
            vec![
                // the coinbase has one input and one output
                simple_coinbase(1),
                simple_spend(2, 0, Sequence::MAX, 1),
                rest_tx(&one_in_two_out, fee, vec![None]),
                rest_tx(&one_in_three_out, fee, vec![None]),
                rest_tx(&two_in_one_out, fee, vec![None, None]),
            ],
        );
        let stats = tx_stats(&block);
        assert_eq!(stats.tx_1_input, 4);
        assert_eq!(stats.tx_1_output, 3);
        assert_eq!(stats.tx_1_input_1_output, 2);
        assert_eq!(stats.tx_1_input_2_output, 1);
    }

    // ---------------------------------------------------------------------
    // TxStats: timelocks
    // ---------------------------------------------------------------------

    const NON_FINAL: Sequence = Sequence::ENABLE_LOCKTIME_NO_RBF;

    /// A block at height 100_000 with a single transaction that has the given
    /// locktime and sequence.
    fn block_with_locktime(lock_time: u32, sequence: Sequence) -> Block {
        synthetic_block(
            100_000,
            vec![simple_coinbase(1), simple_spend(2, lock_time, sequence, 1)],
        )
    }

    #[test]
    fn a_locktime_below_the_timestamp_threshold_is_a_height_locktime() {
        let stats = tx_stats(&block_with_locktime(99_999, NON_FINAL));
        assert_eq!(stats.tx_timelock_height, 1);
        assert_eq!(stats.tx_timelock_timestamp, 0);
    }

    #[test]
    fn a_locktime_above_the_timestamp_threshold_is_a_timestamp_locktime() {
        let stats = tx_stats(&block_with_locktime(1_434_694_400, NON_FINAL));
        assert_eq!(stats.tx_timelock_timestamp, 1);
        assert_eq!(stats.tx_timelock_height, 0);
        // a timestamp is never compared against the block height
        assert_eq!(stats.tx_timelock_too_high, 0);
    }

    #[test]
    fn the_last_height_locktime_is_too_high_and_the_first_timestamp_is_not() {
        // Locktimes below 500000000 are heights, the ones from there on are
        // timestamps. Both transactions have all sequences final, so they
        // could be in a block.
        let stats = tx_stats(&block_with_locktime(499_999_999, Sequence::MAX));
        assert_eq!(stats.tx_timelock_height, 1);
        assert_eq!(stats.tx_timelock_timestamp, 0);
        assert_eq!(stats.tx_timelock_too_high, 1);

        let stats = tx_stats(&block_with_locktime(500_000_000, Sequence::MAX));
        assert_eq!(stats.tx_timelock_height, 0);
        assert_eq!(stats.tx_timelock_timestamp, 1);
        assert_eq!(stats.tx_timelock_too_high, 0);
    }

    #[test]
    fn a_locktime_of_zero_is_not_counted() {
        // An ordinary transaction: no locktime and all sequences final, like
        // the coinbase next to it. Whether it is too high only matters at
        // height zero, where it equals the block height.
        let stats = tx_stats(&block_with_locktime(0, Sequence::MAX));
        assert_eq!(stats.tx_timelock_height, 0);
        assert_eq!(stats.tx_timelock_timestamp, 0);
        assert_eq!(stats.tx_timelock_not_enforced, 0);
    }

    #[test]
    fn a_locktime_is_not_enforced_when_all_sequences_are_final() {
        let stats = tx_stats(&block_with_locktime(99_999, Sequence::MAX));
        assert_eq!(stats.tx_timelock_not_enforced, 1);
        // it is still counted as a height locktime
        assert_eq!(stats.tx_timelock_height, 1);
    }

    #[test]
    fn a_locktime_is_enforced_when_a_sequence_is_not_final() {
        // one non-final input is enough, even next to a final one
        let tx = spending_tx(
            2,
            99_999,
            &[
                (OutPoint::new(fake_txid(1), 0), Sequence::MAX),
                (OutPoint::new(fake_txid(2), 0), NON_FINAL),
            ],
            &[(10_000, p2wpkh_script(1))],
        );
        let block = synthetic_block(
            100_000,
            vec![
                simple_coinbase(1),
                rest_tx(&tx, Some(Amount::from_sat(1_000)), vec![None, None]),
            ],
        );
        let stats = tx_stats(&block);
        assert_eq!(stats.tx_timelock_not_enforced, 0);
    }

    #[test]
    fn a_locktime_at_or_above_the_block_height_is_too_high() {
        // A transaction is only final in a block if its height locktime is
        // *below* the height of that block, so a locktime equal to the block
        // height is already unsatisfiable here. Such transactions do end up in
        // valid blocks: with all sequences final the locktime is not enforced.
        for (lock_time, too_high) in [(99_999, 0), (100_000, 1), (100_001, 1)] {
            let stats = tx_stats(&block_with_locktime(lock_time, Sequence::MAX));
            assert_eq!(
                stats.tx_timelock_too_high, too_high,
                "locktime {} in a block at height 100000",
                lock_time
            );
        }
    }

    #[test]
    fn a_locktime_of_zero_in_the_genesis_block_is_not_too_high() {
        // A locktime of zero means no locktime, even at height zero, where it
        // is otherwise equal to the block height.
        let block = synthetic_block(
            0,
            vec![simple_coinbase(1), simple_spend(2, 0, Sequence::MAX, 1)],
        );
        assert_eq!(tx_stats(&block).tx_timelock_too_high, 0);
    }

    // ---------------------------------------------------------------------
    // TxStats: ephemeral dust
    // ---------------------------------------------------------------------

    /// A block with a zero-fee version 3 parent that creates a dust output and
    /// a version 3 child paying a fee that spends it. `other_output_sat` is
    /// the value of the parent's other output; with 10_000 sat the parent has
    /// exactly one dust output, which is what the rule asks for.
    fn ephemeral_dust_block(other_output_sat: u64) -> Block {
        // 1 sat into a P2WPKH output, which is dust below 294 sat
        ephemeral_dust_block_with(1, other_output_sat, 1)
    }

    /// The same block, with the child spending the parent's output `vout`.
    /// The dust is in output 1, the other output is output 0, so a test can
    /// tell the two apart.
    fn ephemeral_dust_block_spending(other_output_sat: u64, vout: u32) -> Block {
        ephemeral_dust_block_with(1, other_output_sat, vout)
    }

    /// The same block with `dust_sat` in the parent's output 1.
    fn ephemeral_dust_block_with(dust_sat: u64, other_output_sat: u64, vout: u32) -> Block {
        let parent = spending_tx(
            3,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &[
                (other_output_sat, p2wpkh_script(2)),
                (dust_sat, p2wpkh_script(1)),
            ],
        );
        let child = spending_tx(
            3,
            0,
            &[(OutPoint::new(parent.compute_txid(), vout), Sequence::MAX)],
            &[(900, p2wpkh_script(3))],
        );
        synthetic_block(
            100_000,
            vec![
                simple_coinbase(1),
                rest_tx(&parent, Some(Amount::ZERO), vec![None]),
                rest_tx(&child, Some(Amount::from_sat(100)), vec![None]),
            ],
        )
    }

    #[test]
    fn a_child_spending_ephemeral_dust_is_counted() {
        assert_eq!(
            tx_stats(&ephemeral_dust_block(10_000)).tx_spending_ephemeral_dust,
            1
        );
    }

    #[test]
    fn an_output_at_the_dust_threshold_is_not_ephemeral_dust() {
        // 294 sat is the lowest value a P2WPKH output can hold without being
        // dust, so this parent has no dust output at all
        assert_eq!(
            tx_stats(&ephemeral_dust_block_with(294, 10_000, 1)).tx_spending_ephemeral_dust,
            0
        );
        // one sat less and the child spending it counts
        assert_eq!(
            tx_stats(&ephemeral_dust_block_with(293, 10_000, 1)).tx_spending_ephemeral_dust,
            1
        );
    }

    #[test]
    fn unspent_ephemeral_dust_is_not_counted() {
        let mut block = ephemeral_dust_block(10_000);
        block.txdata.pop();
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_needs_the_child_to_spend_the_dust_output() {
        // the child spends the parent's other output and leaves the dust alone
        assert_eq!(
            tx_stats(&ephemeral_dust_block_spending(10_000, 0)).tx_spending_ephemeral_dust,
            0
        );
    }

    #[test]
    fn ephemeral_dust_needs_a_version_3_parent() {
        let mut block = ephemeral_dust_block(10_000);
        block.txdata[1].version = 2;
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_needs_a_parent_without_a_fee() {
        let mut block = ephemeral_dust_block(10_000);
        block.txdata[1].fee = Some(Amount::from_sat(1));
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_needs_a_parent_of_at_most_10000_vbyte() {
        let mut block = ephemeral_dust_block(10_000);
        block.txdata[1].vsize = 10_000;
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 1);
        block.txdata[1].vsize = 10_001;
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_needs_a_parent_with_a_single_dust_output() {
        // a second dust output: the parent was likely handed to a miner
        // out-of-band rather than submitted over the p2p network
        let block = ephemeral_dust_block(1);
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_needs_a_version_3_child() {
        let mut block = ephemeral_dust_block(10_000);
        block.txdata[2].version = 2;
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_needs_a_child_paying_a_fee() {
        let mut block = ephemeral_dust_block(10_000);
        block.txdata[2].fee = Some(Amount::ZERO);
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_needs_a_child_of_at_most_1000_vbyte() {
        let mut block = ephemeral_dust_block(10_000);
        block.txdata[2].vsize = 1_000;
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 1);
        block.txdata[2].vsize = 1_001;
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    #[test]
    fn ephemeral_dust_is_not_counted_when_the_child_has_no_fee_set() {
        // Bitcoin Core reports a fee for every non-coinbase transaction, but
        // the stats must not panic if it ever doesn't.
        let mut block = ephemeral_dust_block(10_000);
        block.txdata[2].fee = None;
        assert_eq!(tx_stats(&block).tx_spending_ephemeral_dust, 0);
    }

    // ---------------------------------------------------------------------
    // InputStats: how old the spent outputs are
    // ---------------------------------------------------------------------

    fn input_stats(block: &Block) -> InputStats {
        let (tx_infos, txns) = decode(block);
        InputStats::from_block(block, "date".to_string(), &tx_infos, &txns)
    }

    const TEST_HEIGHT: i64 = 100_000;

    /// A block at `TEST_HEIGHT` with one transaction spending an output per
    /// entry of `prevout_heights`.
    fn block_spending_outputs_from(prevout_heights: &[i64]) -> Block {
        let outpoints: Vec<_> = (0..prevout_heights.len())
            .map(|i| (OutPoint::new(fake_txid(i as u8 + 1), 0), Sequence::MAX))
            .collect();
        let tx = spending_tx(2, 0, &outpoints, &[(1_000, p2wpkh_script(1))]);
        let prevouts = prevout_heights
            .iter()
            .map(|height| {
                Some(prevout(
                    *height,
                    10_000,
                    ScriptPubkeyType::Witness_v0_KeyHash,
                ))
            })
            .collect();
        synthetic_block(
            TEST_HEIGHT,
            vec![
                simple_coinbase(1),
                rest_tx(&tx, Some(Amount::from_sat(100)), prevouts),
            ],
        )
    }

    #[test]
    fn inputs_spending_outputs_from_the_last_block_are_counted() {
        let block = block_spending_outputs_from(&[TEST_HEIGHT - 1, TEST_HEIGHT - 2]);
        assert_eq!(input_stats(&block).inputs_spending_prev_1_blocks, 1);
    }

    #[test]
    fn inputs_spending_outputs_from_the_last_6_blocks_are_counted() {
        let block = block_spending_outputs_from(&[TEST_HEIGHT - 6, TEST_HEIGHT - 7]);
        assert_eq!(input_stats(&block).inputs_spending_prev_6_blocks, 1);
    }

    #[test]
    fn inputs_spending_outputs_from_the_last_144_blocks_are_counted() {
        let block = block_spending_outputs_from(&[TEST_HEIGHT - 144, TEST_HEIGHT - 145]);
        assert_eq!(input_stats(&block).inputs_spending_prev_144_blocks, 1);
    }

    #[test]
    fn inputs_spending_outputs_from_the_last_2016_blocks_are_counted() {
        let block = block_spending_outputs_from(&[TEST_HEIGHT - 2016, TEST_HEIGHT - 2017]);
        assert_eq!(input_stats(&block).inputs_spending_prev_2016_blocks, 1);
    }

    #[test]
    fn the_age_windows_build_on_each_other() {
        let block = block_spending_outputs_from(&[TEST_HEIGHT - 1]);
        let stats = input_stats(&block);
        assert_eq!(stats.inputs_spending_prev_1_blocks, 1);
        assert_eq!(stats.inputs_spending_prev_6_blocks, 1);
        assert_eq!(stats.inputs_spending_prev_144_blocks, 1);
        assert_eq!(stats.inputs_spending_prev_2016_blocks, 1);
    }

    /// A block at `TEST_HEIGHT` in which a child spends an output its parent
    /// creates in the same block. `child_prevout_height` is what the node
    /// reports as the height of that output.
    fn same_block_spend_block(child_prevout_height: i64) -> Block {
        let parent = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &[(10_000, p2wpkh_script(1))],
        );
        let child = spending_tx(
            2,
            0,
            &[(OutPoint::new(parent.compute_txid(), 0), Sequence::MAX)],
            &[(9_000, p2wpkh_script(2))],
        );
        let fee = Some(Amount::from_sat(1_000));
        synthetic_block(
            TEST_HEIGHT,
            vec![
                simple_coinbase(1),
                rest_tx(
                    &parent,
                    fee,
                    vec![Some(prevout(
                        TEST_HEIGHT - 5_000,
                        11_000,
                        ScriptPubkeyType::Witness_v0_KeyHash,
                    ))],
                ),
                rest_tx(
                    &child,
                    fee,
                    vec![Some(prevout(
                        child_prevout_height,
                        10_000,
                        ScriptPubkeyType::Witness_v0_KeyHash,
                    ))],
                ),
            ],
        )
    }

    #[test]
    fn an_output_spent_in_the_block_it_was_created_in_is_counted() {
        // Bitcoin Core reports the block's own height for an output that was
        // created in this very block.
        let stats = input_stats(&same_block_spend_block(TEST_HEIGHT));
        assert_eq!(stats.inputs_spend_in_same_block, 1);
        // The age of the same-block spend is 0, so it falls into every window.
        // The parent spends a 5000 block old output and falls into none.
        assert_eq!(stats.inputs_spending_prev_1_blocks, 1);
        assert_eq!(stats.inputs_spending_prev_2016_blocks, 1);
    }

    #[test]
    fn a_same_block_spend_is_found_by_txid_even_with_a_zero_prevout_height() {
        // Bitcoin Core doesn't report a height of zero here, but the txid check
        // is kept as a safety net in case a node ever does. The age then stays
        // zero instead of becoming the block height.
        let stats = input_stats(&same_block_spend_block(0));
        assert_eq!(stats.inputs_spend_in_same_block, 1);
        assert_eq!(stats.inputs_spending_prev_1_blocks, 1);
    }

    #[test]
    fn the_coinbase_input_is_not_counted_as_spending_an_output() {
        let block = synthetic_block(TEST_HEIGHT, vec![simple_coinbase(1)]);
        let stats = input_stats(&block);
        assert_eq!(stats.inputs_coinbase, 1);
        assert_eq!(stats.inputs_spend_in_same_block, 0);
        assert_eq!(stats.inputs_spending_prev_2016_blocks, 0);
    }

    // ---------------------------------------------------------------------
    // Pay-to-anchor inputs and outputs
    // ---------------------------------------------------------------------

    fn output_stats(block: &Block) -> OutputStats {
        let (tx_infos, _) = decode(block);
        OutputStats::from_block(block, "date".to_string(), &tx_infos)
    }

    /// The P2A output script `OP_PUSHNUM_1 OP_PUSHBYTES_2 4e73`.
    fn p2a_script() -> ScriptBuf {
        ScriptBuf::from_bytes(vec![0x51, 0x02, 0x4e, 0x73])
    }

    /// A block with one transaction spending a P2A output per entry of `values`.
    fn block_spending_anchors(values: &[u64]) -> Block {
        let outpoints: Vec<_> = (0..values.len())
            .map(|i| (OutPoint::new(fake_txid(i as u8 + 1), 0), Sequence::MAX))
            .collect();
        let tx = spending_tx(2, 0, &outpoints, &[(1_000, p2wpkh_script(1))]);
        let prevouts = values
            .iter()
            .map(|value| Some(prevout(TEST_HEIGHT - 1, *value, ScriptPubkeyType::Anchor)))
            .collect();
        synthetic_block(
            TEST_HEIGHT,
            vec![
                simple_coinbase(1),
                rest_tx(&tx, Some(Amount::from_sat(100)), prevouts),
            ],
        )
    }

    #[test]
    fn spent_anchor_outputs_below_240_sat_are_dust() {
        let stats = input_stats(&block_spending_anchors(&[100, 239, 240, 241]));
        assert_eq!(stats.inputs_p2a, 4);
        // every value below 240 sat counts, not just the one right below it
        assert_eq!(stats.inputs_p2a_dust, 2);
    }

    #[test]
    fn anchor_inputs_are_not_counted_as_unknown() {
        // The input itself is empty, so it can only be recognized as an anchor
        // spend through the type Bitcoin Core reports for the output it spends.
        let stats = input_stats(&block_spending_anchors(&[240]));
        assert_eq!(stats.inputs_p2a, 1);
        assert_eq!(stats.inputs_unknown, 0);
    }

    #[test]
    fn anchor_outputs_below_240_sat_are_dust() {
        let tx = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &[
                (100, p2a_script()),
                (239, p2a_script()),
                (240, p2a_script()),
                (241, p2a_script()),
            ],
        );
        let block = synthetic_block(
            TEST_HEIGHT,
            vec![
                simple_coinbase(1),
                rest_tx(&tx, Some(Amount::from_sat(100)), vec![None]),
            ],
        );
        let stats = output_stats(&block);
        assert_eq!(stats.outputs_p2a, 4);
        // every value below 240 sat counts, not just the one right below it
        assert_eq!(stats.outputs_p2a_dust, 2);
        assert_eq!(stats.outputs_p2a_amount, 820);
    }

    #[test]
    fn an_anchor_spend_with_a_witness_is_only_counted_as_an_anchor_spend() {
        // Anchor outputs are spendable by anyone and only relayed with an empty
        // witness, but a miner can mine a spend that carries one. Its 64 byte
        // witness looks like a taproot key path spend, but the output it spends
        // makes it an anchor spend, and it is counted as that and nothing else.
        let mut tx = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &[(1_000, p2wpkh_script(1))],
        );
        tx.input[0].witness = Witness::from_slice(&[[0u8; 64]]);
        let block = synthetic_block(
            TEST_HEIGHT,
            vec![
                simple_coinbase(1),
                rest_tx(
                    &tx,
                    Some(Amount::from_sat(100)),
                    vec![Some(prevout(
                        TEST_HEIGHT - 1,
                        240,
                        ScriptPubkeyType::Anchor,
                    ))],
                ),
            ],
        );
        let stats = input_stats(&block);
        assert_eq!(stats.inputs_p2a, 1);
        assert_eq!(stats.inputs_p2tr_keypath, 0);
        assert_eq!(stats.inputs_unknown, 0);
        // every input, the coinbase one included, is in exactly one type
        let counted_by_type = stats.inputs_p2pk
            + stats.inputs_p2pkh
            + stats.inputs_nested_p2wpkh
            + stats.inputs_p2wpkh
            + stats.inputs_p2ms
            + stats.inputs_p2sh
            + stats.inputs_nested_p2wsh
            + stats.inputs_p2wsh
            + stats.inputs_coinbase
            + stats.inputs_witness_coinbase
            + stats.inputs_p2tr_keypath
            + stats.inputs_p2tr_scriptpath
            + stats.inputs_p2a
            + stats.inputs_unknown;
        assert_eq!(counted_by_type, 2);
    }

    // ---------------------------------------------------------------------
    // OutputStats: OP_RETURN data and coinbase outputs
    // ---------------------------------------------------------------------

    use super::calculate_opreturn_data_size;

    #[test]
    fn a_script_that_is_not_an_op_return_has_no_op_return_data() {
        assert_eq!(calculate_opreturn_data_size(&p2wpkh_script(1)), 0);
    }

    #[test]
    fn a_bare_op_return_has_no_data() {
        assert_eq!(
            calculate_opreturn_data_size(&ScriptBuf::from_bytes(vec![0x6a])),
            0
        );
    }

    #[test]
    fn op_return_data_is_the_length_of_a_single_push() {
        // OP_RETURN OP_PUSHBYTES_3 010203
        let script = ScriptBuf::from_bytes(vec![0x6a, 0x03, 0x01, 0x02, 0x03]);
        assert_eq!(calculate_opreturn_data_size(&script), 3);
    }

    #[test]
    fn op_return_data_adds_up_several_pushes() {
        // OP_RETURN OP_PUSHBYTES_3 010203 OP_PUSHBYTES_2 0405
        let script = ScriptBuf::from_bytes(vec![0x6a, 0x03, 0x01, 0x02, 0x03, 0x02, 0x04, 0x05]);
        assert_eq!(calculate_opreturn_data_size(&script), 5);
    }

    #[test]
    fn op_return_data_does_not_count_opcodes() {
        // OP_RETURN OP_PUSHNUM_1 OP_ADD
        let script = ScriptBuf::from_bytes(vec![0x6a, 0x51, 0x93]);
        assert_eq!(calculate_opreturn_data_size(&script), 0);
    }

    #[test]
    fn op_return_data_stops_at_a_truncated_push() {
        // OP_RETURN OP_PUSHBYTES_3 010203 OP_PUSHBYTES_4 0405, with the last
        // push claiming four bytes while only two follow
        let script = ScriptBuf::from_bytes(vec![0x6a, 0x03, 0x01, 0x02, 0x03, 0x04, 0x04, 0x05]);
        assert_eq!(calculate_opreturn_data_size(&script), 3);
    }

    #[test]
    fn op_return_data_does_not_count_the_pushdata_length_byte() {
        // OP_RETURN OP_PUSHDATA1 0x50 <80 bytes>: the usual 80 byte payload
        // needs OP_PUSHDATA1, which takes the length as an extra byte
        let mut v = vec![0x6a, 0x4c, 0x50];
        v.extend([0x42; 80]);
        assert_eq!(calculate_opreturn_data_size(&ScriptBuf::from_bytes(v)), 80);
    }

    /// The OP_RETURN script a coinbase commits the witness root hash in:
    /// `OP_RETURN OP_PUSHBYTES_36 aa21a9ed <32 byte commitment>`.
    fn witness_commitment_script() -> ScriptBuf {
        let mut v = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
        v.extend([0x11; 32]);
        ScriptBuf::from_bytes(v)
    }

    #[test]
    fn the_outputs_of_the_coinbase_are_counted_separately() {
        let coinbase = coinbase_tx(
            &[
                (5_000_000_000, p2wpkh_script(1)),
                (0, witness_commitment_script()),
            ],
            0,
            Sequence::MAX,
        );
        let spend = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &[(1_000, p2wpkh_script(2))],
        );
        let block = synthetic_block(
            TEST_HEIGHT,
            vec![
                rest_tx(&coinbase, None, vec![None]),
                rest_tx(&spend, Some(Amount::from_sat(100)), vec![None]),
            ],
        );
        let stats = output_stats(&block);
        assert_eq!(stats.outputs_coinbase, 2);
        assert_eq!(stats.outputs_coinbase_p2wpkh, 1);
        assert_eq!(stats.outputs_coinbase_opreturn, 1);
        // the transaction after the coinbase is not counted as coinbase
        assert_eq!(stats.outputs_p2wpkh, 2);
    }

    #[test]
    fn a_witness_commitment_is_counted_in_the_coinbase() {
        let coinbase = coinbase_tx(&[(0, witness_commitment_script())], 0, Sequence::MAX);
        let block = synthetic_block(TEST_HEIGHT, vec![rest_tx(&coinbase, None, vec![None])]);
        let stats = output_stats(&block);
        assert_eq!(stats.outputs_opreturn, 1);
        assert_eq!(stats.outputs_opreturn_coinbase_witness_commitment, 1);
        assert_eq!(stats.outputs_opreturn_bytes, 36);
    }

    #[test]
    fn a_witness_commitment_outside_the_coinbase_is_not_counted_as_one() {
        let spend = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &[(0, witness_commitment_script())],
        );
        let block = synthetic_block(
            TEST_HEIGHT,
            vec![
                simple_coinbase(1),
                rest_tx(&spend, Some(Amount::from_sat(100)), vec![None]),
            ],
        );
        let stats = output_stats(&block);
        assert_eq!(stats.outputs_opreturn, 1);
        assert_eq!(stats.outputs_opreturn_coinbase_witness_commitment, 0);
    }

    // ---------------------------------------------------------------------
    // OutputStats: the output types
    // ---------------------------------------------------------------------

    /// A public key on the curve, compressed (33 byte) or uncompressed (65 byte).
    fn pubkey_bytes(compressed: bool) -> Vec<u8> {
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let secret = bitcoin::secp256k1::SecretKey::from_slice(&[0x11; 32])
            .expect("the secret key to be valid");
        let public = bitcoin::secp256k1::PublicKey::from_secret_key(&secp, &secret);
        if compressed {
            public.serialize().to_vec()
        } else {
            public.serialize_uncompressed().to_vec()
        }
    }

    /// A P2PK output script: `<pubkey> OP_CHECKSIG`.
    fn p2pk_script(compressed: bool) -> ScriptBuf {
        let key = pubkey_bytes(compressed);
        let mut v = vec![key.len() as u8];
        v.extend(key);
        v.push(0xac);
        ScriptBuf::from_bytes(v)
    }

    /// A bare 1-of-1 multisig output script.
    fn p2ms_script() -> ScriptBuf {
        let key = pubkey_bytes(true);
        let mut v = vec![0x51, key.len() as u8];
        v.extend(key);
        v.extend([0x51, 0xae]);
        ScriptBuf::from_bytes(v)
    }

    /// A P2WSH output script.
    fn p2wsh_script() -> ScriptBuf {
        let mut v = vec![0x00, 0x20];
        v.extend([0x22; 32]);
        ScriptBuf::from_bytes(v)
    }

    /// A P2TR output script.
    fn p2tr_script() -> ScriptBuf {
        let mut v = vec![0x51, 0x20];
        v.extend([0x33; 32]);
        ScriptBuf::from_bytes(v)
    }

    /// A script that is none of the known output types: `OP_PUSHNUM_2 OP_ADD`.
    fn unknown_script() -> ScriptBuf {
        ScriptBuf::from_bytes(vec![0x52, 0x93])
    }

    /// A block whose coinbase and whose second transaction both pay
    /// `value_sat` to each of `scripts`.
    fn block_with_outputs(value_sat: u64, scripts: &[ScriptBuf]) -> Block {
        let outputs: Vec<(u64, ScriptBuf)> = scripts
            .iter()
            .map(|script| (value_sat, script.clone()))
            .collect();
        let coinbase = coinbase_tx(&outputs, 0, Sequence::MAX);
        let spend = spending_tx(
            2,
            0,
            &[(OutPoint::new(fake_txid(1), 0), Sequence::MAX)],
            &outputs,
        );
        synthetic_block(
            TEST_HEIGHT,
            vec![
                rest_tx(&coinbase, None, vec![None]),
                rest_tx(
                    &spend,
                    Some(Amount::from_sat(100)),
                    vec![Some(prevout(
                        TEST_HEIGHT - 10,
                        1_100,
                        ScriptPubkeyType::Witness_v0_KeyHash,
                    ))],
                ),
            ],
        )
    }

    #[test]
    fn pay_to_public_key_outputs_are_counted_with_their_amount() {
        let stats = output_stats(&block_with_outputs(1_000, &[p2pk_script(true)]));
        assert_eq!(stats.outputs_p2pk, 2);
        assert_eq!(stats.outputs_p2pk_amount, 2_000);
        assert_eq!(stats.outputs_coinbase_p2pk, 1);
    }

    #[test]
    fn bare_multisig_outputs_are_counted_with_their_amount() {
        let stats = output_stats(&block_with_outputs(1_000, &[p2ms_script()]));
        assert_eq!(stats.outputs_p2ms, 2);
        assert_eq!(stats.outputs_p2ms_amount, 2_000);
        assert_eq!(stats.outputs_coinbase_p2ms, 1);
    }

    #[test]
    fn outputs_of_an_unknown_type_are_counted_with_their_amount() {
        let stats = output_stats(&block_with_outputs(1_000, &[unknown_script()]));
        assert_eq!(stats.outputs_unknown, 2);
        assert_eq!(stats.outputs_unknown_amount, 2_000);
        assert_eq!(stats.outputs_coinbase_unknown, 1);
    }

    #[test]
    fn the_amount_burned_in_an_op_return_output_is_counted() {
        // OP_RETURN OP_PUSHBYTES_3 010203
        let script = ScriptBuf::from_bytes(vec![0x6a, 0x03, 0x01, 0x02, 0x03]);
        let stats = output_stats(&block_with_outputs(1_000, &[script]));
        assert_eq!(stats.outputs_opreturn, 2);
        assert_eq!(stats.outputs_opreturn_amount, 2_000);
    }

    #[test]
    fn the_coinbase_outputs_are_counted_for_every_script_type() {
        let stats = output_stats(&block_with_outputs(
            1_000,
            &[
                p2pk_script(true),
                p2ms_script(),
                p2wsh_script(),
                p2tr_script(),
                unknown_script(),
            ],
        ));
        assert_eq!(stats.outputs_coinbase, 5);
        assert_eq!(stats.outputs_coinbase_p2pk, 1);
        assert_eq!(stats.outputs_coinbase_p2ms, 1);
        assert_eq!(stats.outputs_coinbase_p2wsh, 1);
        assert_eq!(stats.outputs_coinbase_p2tr, 1);
        assert_eq!(stats.outputs_coinbase_unknown, 1);
    }

    /// An OmniLayer OP_RETURN: `OP_RETURN OP_PUSHBYTES_20 "omni" <16 byte>`.
    fn omni_script() -> ScriptBuf {
        let mut v = vec![0x6a, 0x14];
        v.extend(b"omni");
        v.extend([0x44; 16]);
        ScriptBuf::from_bytes(v)
    }

    /// A BIP 47 payment code notification OP_RETURN: `OP_RETURN OP_PUSHDATA1 80
    /// <version> <features> <sign> <x value> <chain code> <13 zero byte>`.
    fn bip47_script() -> ScriptBuf {
        let mut payload = vec![0x01, 0x00, 0x02];
        payload.extend([0x55; 32]);
        payload.extend([0x66; 32]);
        payload.extend([0x00; 13]);
        let mut v = vec![0x6a, 0x4c, payload.len() as u8];
        v.extend(payload);
        ScriptBuf::from_bytes(v)
    }

    /// A CoreDao OP_RETURN: `OP_RETURN OP_PUSHBYTES_45 "CORE" <version> <40 byte>`.
    fn coredao_script() -> ScriptBuf {
        let mut v = vec![0x6a, 0x2d];
        v.extend(b"CORE");
        v.push(0x01);
        v.extend([0x77; 40]);
        ScriptBuf::from_bytes(v)
    }

    /// An ExSat OP_RETURN: `OP_RETURN OP_PUSHBYTES_18 "EXSAT" <version> <12 byte>`.
    fn exsat_script() -> ScriptBuf {
        let mut v = vec![0x6a, 0x12];
        v.extend(b"EXSAT");
        v.push(0x01);
        v.extend([0x88; 12]);
        ScriptBuf::from_bytes(v)
    }

    /// A Hathor Network OP_RETURN: `OP_RETURN OP_PUSHBYTES_36 "Hath" <32 byte>`.
    fn hathor_script() -> ScriptBuf {
        let mut v = vec![0x6a, 0x24];
        v.extend(b"Hath");
        v.extend([0x99; 32]);
        ScriptBuf::from_bytes(v)
    }

    #[test]
    fn op_return_outputs_are_counted_by_their_flavor() {
        let stats = output_stats(&block_with_outputs(0, &[omni_script(), bip47_script()]));
        assert_eq!(stats.outputs_opreturn, 4);
        assert_eq!(stats.outputs_opreturn_omnilayer, 2);
        assert_eq!(stats.outputs_opreturn_bip47_payment_code, 2);
    }

    #[test]
    fn the_merged_mining_markers_are_only_counted_in_the_coinbase() {
        // the same outputs are in the coinbase and in the transaction after it
        let stats = output_stats(&block_with_outputs(
            0,
            &[coredao_script(), exsat_script(), hathor_script()],
        ));
        assert_eq!(stats.outputs_opreturn, 6);
        assert_eq!(stats.outputs_opreturn_coinbase_coredao, 1);
        assert_eq!(stats.outputs_opreturn_coinbase_exsat, 1);
        assert_eq!(stats.outputs_opreturn_coinbase_hathor, 1);
    }

    // ---------------------------------------------------------------------
    // FeerateStats
    // ---------------------------------------------------------------------

    fn feerate_stats(block: &Block) -> FeerateStats {
        let (tx_infos, _) = decode(block);
        FeerateStats::from_block(block, "date".to_string(), &tx_infos)
    }

    /// A block whose transactions pay the given fees. Every transaction is
    /// 100 vbyte and 110 byte, so a fee of 100 sat is a fee rate of 1 sat/vB.
    fn block_with_fees(fees: &[Option<u64>]) -> Block {
        let mut txdata = vec![simple_coinbase(1)];
        for (i, fee) in fees.iter().enumerate() {
            let tx = spending_tx(
                2,
                0,
                &[(OutPoint::new(fake_txid(i as u8 + 1), 0), Sequence::MAX)],
                &[(1_000, p2wpkh_script(1))],
            );
            let mut tx = rest_tx(&tx, fee.map(Amount::from_sat), vec![None]);
            tx.vsize = 100;
            tx.size = 110;
            txdata.push(tx);
        }
        synthetic_block(TEST_HEIGHT, txdata)
    }

    #[test]
    fn transactions_are_counted_in_fee_rate_bands() {
        // two transactions per band: one at the lower boundary of the band and
        // one just below the next one
        let stats = feerate_stats(&block_with_fees(&[
            Some(99),
            Some(100),
            Some(199),
            Some(200),
            Some(499),
            Some(500),
            Some(999),
            Some(1_000),
            Some(2_499),
            Some(2_500),
            Some(4_999),
            Some(5_000),
            Some(9_999),
            Some(10_000),
            Some(24_999),
            Some(25_000),
            Some(49_999),
            Some(50_000),
            Some(99_999),
            Some(100_000),
        ]));
        assert_eq!(stats.below_1_sat_vbyte, 1);
        assert_eq!(stats.feerate_1_2_sat_vbyte, 2);
        assert_eq!(stats.feerate_2_5_sat_vbyte, 2);
        assert_eq!(stats.feerate_5_10_sat_vbyte, 2);
        assert_eq!(stats.feerate_10_25_sat_vbyte, 2);
        assert_eq!(stats.feerate_25_50_sat_vbyte, 2);
        assert_eq!(stats.feerate_50_100_sat_vbyte, 2);
        assert_eq!(stats.feerate_100_250_sat_vbyte, 2);
        assert_eq!(stats.feerate_250_500_sat_vbyte, 2);
        assert_eq!(stats.feerate_500_1000_sat_vbyte, 2);
        assert_eq!(stats.feerate_1000_plus_sat_vbyte, 1);
    }

    #[test]
    fn a_transaction_paying_a_fee_of_zero_is_counted() {
        let stats = feerate_stats(&block_with_fees(&[Some(0)]));
        assert_eq!(stats.zero_fee_tx, 1);
        assert_eq!(stats.below_1_sat_vbyte, 1);
    }

    #[test]
    fn the_coinbase_is_left_out_of_the_fee_rate_stats() {
        let stats = feerate_stats(&block_with_fees(&[]));
        // the coinbase has a size and no fee, so counting it would show here
        assert_eq!(stats.size_sum, 0);
        assert_eq!(stats.zero_fee_tx, 0);
        assert_eq!(stats.fee_min, 0);
        assert_eq!(stats.fee_max, 0);
        assert_eq!(stats.fee_sum, 0);
        assert_eq!(stats.fee_avg, 0.0);
        assert_eq!(stats.fee_50th_percentile, 0);
        assert_eq!(stats.size_avg, 0.0);
        assert_eq!(stats.feerate_min, 0.0);
        assert_eq!(stats.feerate_max, 0.0);
        assert_eq!(stats.feerate_avg, 0.0);
        // a NaN percentile is stored as 0, the database column is NOT NULL
        assert_eq!(stats.feerate_50th_percentile, 0.0);
    }

    #[test]
    fn the_fee_rate_stats_of_a_single_transaction() {
        let stats = feerate_stats(&block_with_fees(&[Some(1_000)]));
        assert_eq!(stats.fee_min, 1_000);
        assert_eq!(stats.fee_max, 1_000);
        assert_eq!(stats.fee_50th_percentile, 1_000);
        assert_eq!(stats.fee_sum, 1_000);
        assert_eq!(stats.fee_avg, 1_000.0);
        assert_eq!(stats.size_min, 110);
        assert_eq!(stats.size_max, 110);
        assert_eq!(stats.size_sum, 110);
        assert_eq!(stats.feerate_min, 10.0);
        assert_eq!(stats.feerate_max, 10.0);
        assert_eq!(stats.feerate_avg, 10.0);
    }

    #[test]
    fn the_fee_rate_stats_of_two_transactions() {
        let stats = feerate_stats(&block_with_fees(&[Some(100), Some(300)]));
        assert_eq!(stats.fee_min, 100);
        assert_eq!(stats.fee_max, 300);
        assert_eq!(stats.fee_sum, 400);
        assert_eq!(stats.fee_avg, 200.0);
        assert_eq!(stats.size_sum, 220);
        assert_eq!(stats.feerate_min, 1.0);
        assert_eq!(stats.feerate_max, 3.0);
        assert_eq!(stats.feerate_avg, 2.0);
    }

    #[test]
    fn a_block_without_transactions_is_an_error() {
        // Every block has a coinbase transaction, but a block that somehow
        // arrives without one must not panic while its stats are generated.
        let block = synthetic_block(TEST_HEIGHT, vec![]);
        match Stats::from_block(block) {
            Err(crate::stats::StatsError::NoTransactions) => (),
            other => panic!("expected an error, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn a_transaction_without_a_fee_is_counted_like_one_paying_zero() {
        // Bitcoin Core reports a fee for every non-coinbase transaction. If it
        // ever doesn't, the missing fee is treated as zero throughout these
        // stats - in the fee sum, in the percentiles and in the fee rate bands
        // - so the zero fee count has to agree with that.
        let stats = feerate_stats(&block_with_fees(&[None]));
        assert_eq!(stats.below_1_sat_vbyte, 1);
        assert_eq!(stats.zero_fee_tx, 1);
        assert_eq!(stats.fee_sum, 0);
    }

    // ---------------------------------------------------------------------
    // ScriptStats
    //
    // These tests pick transactions with real signatures and public keys out
    // of the fixture blocks rather than building them by hand. Parsing a
    // fixture is by far the most expensive thing the tests do, so each file is
    // read and deserialized at most once per test binary and then handed out
    // as a `&'static Block`.
    // ---------------------------------------------------------------------

    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    /// Loads `testdata/<name>.json`, parsing it only the first time it is asked for.
    fn fixture(name: &str) -> &'static Block {
        static CACHE: OnceLock<Mutex<HashMap<String, &'static Block>>> = OnceLock::new();
        let mut cache = CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        cache.entry(name.to_string()).or_insert_with(|| {
            let buffer = BufReader::new(File::open(format!("./testdata/{}.json", name)).unwrap());
            let mut de = serde_json::Deserializer::from_reader(buffer);
            let block = Block::deserialize(&mut de).expect("test block json to be valid");
            &*Box::leak(Box::new(block))
        })
    }

    /// A block with the header of the fixture `name` and the transactions of
    /// that fixture at `indices`. The coinbase transaction always comes first
    /// and only once, whether or not `indices` lists it. The header keeps the
    /// size, stripped size and weight of the whole fixture block, so don't
    /// assert on those.
    fn block_from_txs(name: &str, indices: &[usize]) -> Block {
        let source = fixture(name);
        let mut txdata = vec![source.txdata[0].clone()];
        txdata.extend(
            indices
                .iter()
                .filter(|index| **index != 0)
                .map(|index| source.txdata[*index].clone()),
        );
        Block {
            hash: source.hash,
            size: source.size,
            stripped_size: source.stripped_size,
            weight: source.weight,
            height: source.height,
            version: source.version,
            txdata,
            time: source.time,
            nonce: source.nonce,
            bits: source.bits.clone(),
        }
    }

    fn script_stats(block: &Block) -> ScriptStats {
        let (tx_infos, _) = decode(block);
        ScriptStats::from_block(block, "date".to_string(), &tx_infos)
    }

    #[test]
    fn ecdsa_signatures_are_counted_by_their_length() {
        let stats = script_stats(&block_from_txs("739990", &[157, 3, 6]));
        assert_eq!(stats.sigs_ecdsa, 3);
        assert_eq!(stats.sigs_ecdsa_strict_der, 3);
        assert_eq!(stats.sigs_ecdsa_length_less_70byte, 0);
        assert_eq!(stats.sigs_ecdsa_length_70byte, 1);
        assert_eq!(stats.sigs_ecdsa_length_71byte, 1);
        assert_eq!(stats.sigs_ecdsa_length_72byte, 1);
        assert_eq!(stats.sigs_ecdsa_length_73byte, 0);

        let stats = script_stats(&block_from_txs("361582", &[26]));
        assert_eq!(stats.sigs_ecdsa_length_73byte, 1);
    }

    #[test]
    fn ecdsa_signatures_are_counted_by_their_r_and_s_value() {
        // three signatures with a low r (one of them with a high s), one with a
        // high r and a low s, and one with both a high r and a high s
        let stats = script_stats(&block_from_txs("361582", &[23, 25, 26]));
        assert_eq!(stats.sigs_ecdsa, 5);
        assert_eq!(stats.sigs_ecdsa_low_r, 3);
        assert_eq!(stats.sigs_ecdsa_high_r, 2);
        assert_eq!(stats.sigs_ecdsa_low_s, 3);
        assert_eq!(stats.sigs_ecdsa_high_s, 2);
        assert_eq!(stats.sigs_ecdsa_low_rs, 2);
        assert_eq!(stats.sigs_ecdsa_high_rs, 1);
        assert_eq!(stats.sigs_ecdsa_low_r_high_s, 1);
        assert_eq!(stats.sigs_ecdsa_high_r_low_s, 1);
    }

    #[test]
    fn schnorr_signatures_are_counted_on_their_own() {
        // a taproot key path spend
        let stats = script_stats(&block_from_txs("739990", &[619]));
        assert_eq!(stats.sigs_schnorr, 1);
        assert_eq!(stats.sigs_ecdsa, 0);
        // the length and sighash counters are only kept for ECDSA signatures
        assert_eq!(stats.sigs_sighashes, 0);
    }

    #[test]
    fn signatures_are_counted_by_their_sighash_flag() {
        // two signatures with SIGHASH_ALL | SIGHASH_ANYONECANPAY
        let stats = script_stats(&block_from_txs("739990", &[121]));
        assert_eq!(stats.sigs_sighashes, 2);
        assert_eq!(stats.sigs_sighash_all_acp, 2);
        assert_eq!(stats.sigs_sighash_all, 0);
    }

    #[test]
    fn public_keys_are_counted_by_whether_they_are_compressed() {
        // three compressed keys in one transaction, one uncompressed key in another
        let stats = script_stats(&block_from_txs("361582", &[23, 25]));
        assert_eq!(stats.pubkeys, 4);
        assert_eq!(stats.pubkeys_compressed, 3);
        assert_eq!(stats.pubkeys_uncompressed, 1);
        assert_eq!(stats.pubkeys_compressed_inputs, 3);
        assert_eq!(stats.pubkeys_uncompressed_inputs, 1);
        assert_eq!(stats.pubkeys_compressed_outputs, 0);

        // keys in an output are counted separately
        let stats = script_stats(&block_from_txs("739990", &[619]));
        assert_eq!(stats.pubkeys_compressed_outputs, 1);
        assert_eq!(stats.pubkeys_compressed_inputs, 0);
    }

    // ---------------------------------------------------------------------
    // InputStats and ScriptStats: the signatures in an input
    //
    // The signatures here are made up: they are DER encoded and parse, but they
    // don't sign anything. That is enough for the stats, which only look at the
    // shape of a signature, and it is the only way to get at the odd lengths,
    // encodings and sighash flags that the fixture blocks don't contain.
    // ---------------------------------------------------------------------

    /// A single data push of up to 75 bytes.
    fn push(data: &[u8]) -> Vec<u8> {
        let mut v = vec![data.len() as u8];
        v.extend(data);
        v
    }

    /// A DER encoded ECDSA signature with the sighash flag appended:
    /// `0x30 <length> 0x02 <length of r> <r> 0x02 <length of s> <s> <sighash>`.
    fn der_signature(r: &[u8], s: &[u8], sighash: u8) -> Vec<u8> {
        let mut v = vec![0x30, (4 + r.len() + s.len()) as u8, 0x02, r.len() as u8];
        v.extend(r);
        v.extend([0x02, s.len() as u8]);
        v.extend(s);
        v.push(sighash);
        v
    }

    /// A positive, minimally encoded DER integer of `length` byte.
    fn der_integer(length: usize) -> Vec<u8> {
        let mut v = vec![0x11];
        v.extend(vec![0x22; length - 1]);
        v
    }

    /// A strictly DER encoded signature of 71 byte with the given sighash flag.
    fn signature(sighash: u8) -> Vec<u8> {
        der_signature(&der_integer(32), &der_integer(32), sighash)
    }

    /// A signature of `length` byte. Up to 73 byte it is strictly DER encoded;
    /// anything longer is padded with the leading zero bytes that only the lax
    /// DER parser accepts.
    fn signature_of_length(length: usize) -> Vec<u8> {
        let (r, s) = if length <= 73 {
            let r_length = (length - 7) / 2;
            (der_integer(r_length), der_integer(length - 7 - r_length))
        } else {
            let mut r = vec![0x00];
            r.extend(der_integer(32));
            let mut s = vec![0x00; length - 7 - r.len() - 32];
            s.extend(der_integer(32));
            (r, s)
        };
        let signature = der_signature(&r, &s, 0x01);
        assert_eq!(signature.len(), length);
        signature
    }

    /// A signature that is not strictly DER encoded under BIP 66: its R value
    /// is negative.
    fn not_strictly_der_encoded_signature() -> Vec<u8> {
        let mut r = vec![0x80];
        r.extend(vec![0x22; 31]);
        der_signature(&r, &der_integer(32), 0x01)
    }

    /// A P2PK script_sig: `<signature>`.
    fn p2pk_script_sig(signature: &[u8]) -> ScriptBuf {
        ScriptBuf::from_bytes(push(signature))
    }

    /// A bare multisig script_sig: `OP_0 <signature>`.
    fn p2ms_script_sig(signature: &[u8]) -> ScriptBuf {
        let mut v = vec![0x00];
        v.extend(push(signature));
        ScriptBuf::from_bytes(v)
    }

    /// A block with one transaction per script_sig, each spending a single
    /// output of type `prevout_type` with that script_sig and without a
    /// witness.
    fn block_with_script_sigs(prevout_type: ScriptPubkeyType, script_sigs: &[ScriptBuf]) -> Block {
        let mut txdata = vec![simple_coinbase(1)];
        for (index, script_sig) in script_sigs.iter().enumerate() {
            let mut tx = spending_tx(
                2,
                0,
                &[(OutPoint::new(fake_txid(index as u8 + 1), 0), Sequence::MAX)],
                &[(1_000, p2wpkh_script(1))],
            );
            tx.input[0].script_sig = script_sig.clone();
            txdata.push(rest_tx(
                &tx,
                Some(Amount::from_sat(100)),
                vec![Some(prevout(TEST_HEIGHT - 10, 1_100, prevout_type))],
            ));
        }
        synthetic_block(TEST_HEIGHT, txdata)
    }

    #[test]
    fn pay_to_public_key_inputs_are_counted() {
        let block = block_with_script_sigs(
            ScriptPubkeyType::Pubkey,
            &[p2pk_script_sig(&signature(0x01))],
        );
        let stats = input_stats(&block);
        assert_eq!(stats.inputs_p2pk, 1);
        assert_eq!(stats.inputs_spending_legacy, 1);
        assert_eq!(stats.inputs_p2sh, 0);
    }

    #[test]
    fn bare_multisig_inputs_are_counted() {
        let block = block_with_script_sigs(
            ScriptPubkeyType::MultiSig,
            &[p2ms_script_sig(&signature(0x01))],
        );
        let stats = input_stats(&block);
        assert_eq!(stats.inputs_p2ms, 1);
        assert_eq!(stats.inputs_spending_multisig, 1);
        assert_eq!(stats.inputs_spending_p2ms_multisig, 1);
        assert_eq!(stats.inputs_spending_p2sh_multisig, 0);
    }

    #[test]
    fn a_signature_that_is_not_strictly_der_encoded_is_counted() {
        let block = block_with_script_sigs(
            ScriptPubkeyType::Pubkey,
            &[p2pk_script_sig(&not_strictly_der_encoded_signature())],
        );
        let stats = script_stats(&block);
        assert_eq!(stats.sigs_ecdsa, 1);
        assert_eq!(stats.sigs_ecdsa_not_strict_der, 1);
        assert_eq!(stats.sigs_ecdsa_strict_der, 0);
    }

    #[test]
    fn signature_lengths_outside_the_usual_range_are_counted() {
        // 69 byte: r and s of 31 byte each. 74 and 75 byte: r and s of 32 byte
        // with zero bytes in front, one before r and two or three before s.
        let block = block_with_script_sigs(
            ScriptPubkeyType::Pubkey,
            &[
                p2pk_script_sig(&signature_of_length(69)),
                p2pk_script_sig(&signature_of_length(74)),
                p2pk_script_sig(&signature_of_length(75)),
            ],
        );
        let stats = script_stats(&block);
        assert_eq!(stats.sigs_ecdsa, 3);
        assert_eq!(stats.sigs_ecdsa_length_less_70byte, 1);
        assert_eq!(stats.sigs_ecdsa_length_74byte, 1);
        assert_eq!(stats.sigs_ecdsa_length_75byte_or_more, 1);
        assert_eq!(stats.sigs_ecdsa_length_70byte, 0);
        // Signatures this long only parse with the lax DER parser, and their
        // inputs are still counted as pay to public key spends.
        assert_eq!(input_stats(&block).inputs_p2pk, 3);
    }

    #[test]
    fn signatures_are_counted_for_each_of_the_six_sighash_flags() {
        let block = block_with_script_sigs(
            ScriptPubkeyType::Pubkey,
            &[
                p2pk_script_sig(&signature(0x01)),
                p2pk_script_sig(&signature(0x02)),
                p2pk_script_sig(&signature(0x03)),
                p2pk_script_sig(&signature(0x81)),
                p2pk_script_sig(&signature(0x82)),
                p2pk_script_sig(&signature(0x83)),
            ],
        );
        let stats = script_stats(&block);
        assert_eq!(stats.sigs_sighashes, 6);
        assert_eq!(stats.sigs_sighash_all, 1);
        assert_eq!(stats.sigs_sighash_none, 1);
        assert_eq!(stats.sigs_sighash_single, 1);
        assert_eq!(stats.sigs_sighash_all_acp, 1);
        assert_eq!(stats.sigs_sighash_none_acp, 1);
        assert_eq!(stats.sigs_sighash_single_acp, 1);
    }

    #[test]
    fn an_uncompressed_public_key_in_an_output_is_counted() {
        let stats = script_stats(&block_with_outputs(1_000, &[p2pk_script(false)]));
        // one in the coinbase and one in the transaction after it
        assert_eq!(stats.pubkeys, 2);
        assert_eq!(stats.pubkeys_uncompressed, 2);
        assert_eq!(stats.pubkeys_uncompressed_outputs, 2);
        assert_eq!(stats.pubkeys_compressed_outputs, 0);
        assert_eq!(stats.pubkeys_uncompressed_inputs, 0);
    }

    #[test]
    fn a_signature_with_an_undefined_sighash_flag_is_counted_without_a_flag() {
        // 0x00 and 0x04 are no sighash flag, but signatures with them exist
        let block = block_with_script_sigs(
            ScriptPubkeyType::Pubkey,
            &[
                p2pk_script_sig(&signature(0x00)),
                p2pk_script_sig(&signature(0x04)),
            ],
        );
        let stats = script_stats(&block);
        assert_eq!(stats.sigs_ecdsa, 2);
        assert_eq!(stats.sigs_sighashes, 2);
        assert_eq!(stats.sigs_sighash_all, 0);
        assert_eq!(stats.sigs_sighash_none, 0);
        assert_eq!(stats.sigs_sighash_single, 0);
        assert_eq!(stats.sigs_sighash_all_acp, 0);
        assert_eq!(stats.sigs_sighash_none_acp, 0);
        assert_eq!(stats.sigs_sighash_single_acp, 0);
    }

    // ---------------------------------------------------------------------
    // Stats::from_block
    // ---------------------------------------------------------------------

    use super::StatsError;

    #[test]
    fn a_transaction_that_does_not_decode_is_an_error() {
        let mut block = synthetic_block(TEST_HEIGHT, vec![simple_coinbase(1)]);
        block.txdata[0].raw.truncate(10);
        match Stats::from_block(block) {
            Err(StatsError::BitcoinEncode(_)) => (),
            other => panic!("expected a decode error, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn the_date_is_the_day_of_the_block_timestamp() {
        let mut block = synthetic_block(TEST_HEIGHT, vec![simple_coinbase(1)]);
        // 2015-06-19 06:13:20 UTC
        block.time = 1_434_694_400;
        let stats = Stats::from_block(block).expect("the stats to be computed");
        assert_eq!(stats.block.date, "2015-06-19");
        assert_eq!(stats.tx.date, "2015-06-19");
    }
}
