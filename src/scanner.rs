use std::collections::{HashMap, HashSet};
use std::io::Cursor;

use anyhow::{Context, Result};
use zcash_keys::{address::Address, keys::UnifiedFullViewingKey};
use zcash_primitives::{block::Block, transaction::Transaction};
use zcash_protocol::{
    consensus::{BranchId, MainNetwork},
    memo::{Memo, MemoBytes},
};
use zcash_transparent::keys::IncomingViewingKey;

use crate::{decrypt::DecryptedShieldedOutput, decrypt::Wallet};

// ── Scanner output types ───────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Mempool,
    Confirmed,
    Expired,
}

impl Status {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mempool => "mempool",
            Self::Confirmed => "confirmed",
            Self::Expired => "expired",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DetectedOutput {
    pub recipient_address: String,
    pub payee_address: Option<String>,
    pub output_index: usize,
    /// Individual non-change payments retained even when the summary is aggregated.
    pub payment_outputs: Vec<serde_json::Value>,
    pub txid: String,
    pub pool: String,
    pub amount_zats: i64,
    pub is_outgoing: bool,
    pub is_change: bool,
    pub fee_zats: i64,
    pub memo: Option<MemoBytes>,
    pub status: Status,
    pub blockheight: Option<i64>,
}

// ── Public entry points ────────────────────────────────────────────────────

/// Scans a raw block for outputs decryptable by any view key.
pub fn scan_block(bytes: &[u8], view_keys: &[Wallet], height: u32) -> Result<Vec<DetectedOutput>> {
    let block = Block::read(Cursor::new(bytes), &MainNetwork).context("failed to parse block")?;
    let (_, transactions) = block.into_parts();

    let t_index = transparent_index(view_keys);

    let mut outputs = Vec::new();
    for tx in transactions {
        outputs.extend(scan_transaction(
            &tx,
            view_keys,
            &t_index,
            Status::Confirmed,
            height,
            Some(i64::from(height)),
        ));
    }
    Ok(outputs)
}

/// Scans a raw mempool transaction for outputs decryptable by any view key.
pub fn scan_mempool_tx(
    bytes: &[u8],
    view_keys: &[Wallet],
    chain_tip: u32,
) -> Result<Vec<DetectedOutput>> {
    let branch_id = BranchId::for_height(&MainNetwork, chain_tip.into());
    let tx = Transaction::read(Cursor::new(bytes), branch_id)
        .context("failed to parse mempool transaction")?;

    // "Mempool height" used for trial decryption is chain_tip + 1.
    let effective_height = chain_tip.saturating_add(1);
    let t_index = transparent_index(view_keys);

    Ok(scan_transaction(
        &tx,
        view_keys,
        &t_index,
        Status::Mempool,
        effective_height,
        None,
    ))
}

// ── Internal helpers ───────────────────────────────────────────────────────

fn scan_transaction(
    tx: &Transaction,
    view_keys: &[Wallet],
    t_index: &[(String, Vec<u8>)],
    status: Status,
    effective_height: u32,
    blockheight: Option<i64>,
) -> Vec<DetectedOutput> {
    if view_keys.is_empty() {
        return Vec::new();
    }

    let txid = tx.txid().to_string();

    // Extract the public fee from the transaction's value balances.
    // For a purely shielded transaction, the fee equals the sum of value balances.
    let fee_zats: i64 = tx
        .orchard_bundle()
        .map(|b| i64::from(*b.value_balance()))
        .unwrap_or(0)
        + tx.sapling_bundle()
            .map(|b| i64::from(*b.value_balance()))
            .unwrap_or(0)
        + tx.ironwood_bundle()
            .map(|b| i64::from(*b.value_balance()))
            .unwrap_or(0);

    let mut found =
        scan_shielded_outputs(tx, view_keys, effective_height, &txid, status, blockheight);
    found.extend(scan_transparent_outputs(
        tx,
        t_index,
        &txid,
        status,
        blockheight,
    ));

    // Attach the fee to every detected output before aggregating.
    for o in &mut found {
        o.fee_zats = fee_zats;
    }

    aggregate_outputs(found)
}

/// Aggregates detected outputs by (recipient_address, txid, is_outgoing),
/// summing amounts (excluding change) and joining pool names with "+".
fn aggregate_outputs(outputs: Vec<DetectedOutput>) -> Vec<DetectedOutput> {
    let mut groups: HashMap<(String, String, bool), Vec<DetectedOutput>> = HashMap::new();
    for output in outputs {
        let key = (
            output.recipient_address.clone(),
            output.txid.clone(),
            output.is_outgoing,
        );
        groups.entry(key).or_default().push(output);
    }

    let mut result = Vec::with_capacity(groups.len());
    for (_, group) in groups {
        // Sum only non-change outputs — change notes stay in the wallet
        // and should not inflate the outgoing amount.
        let amount_zats: i64 = group
            .iter()
            .filter(|o| !o.is_change)
            .map(|o| o.amount_zats)
            .sum();
        let pools: Vec<String> = {
            let set: HashSet<String> = group.iter().map(|o| o.pool.clone()).collect();
            let mut v: Vec<String> = set.into_iter().collect();
            v.sort();
            v
        };
        let pool = pools.join("+");
        // Change memos (including empty MemoBytes) must never mask payment memos.
        let memo = group.iter().filter(|o| !o.is_change).find_map(|o| {
            o.memo
                .as_ref()
                .filter(|m| matches!(Memo::try_from(*m), Ok(Memo::Text(_))))
                .cloned()
        });
        let payment_outputs: Vec<_> = group
            .iter()
            .filter(|o| !o.is_change)
            .map(|o| {
                serde_json::json!({
                    "pool": o.pool,
                    "output_index": o.output_index,
                    "payee_address": o.payee_address,
                    "amount_zats": o.amount_zats,
                    "memo": o.memo.as_ref().and_then(text_memo),
                    "memo_hex": o.memo.as_ref().map(|m| hex::encode(m.as_array())),
                })
            })
            .collect();
        let mut payees: Vec<_> = group
            .iter()
            .filter(|o| !o.is_change)
            .filter_map(|o| o.payee_address.clone())
            .collect();
        payees.sort();
        payees.dedup();
        let payee_address = if payees.len() == 1 {
            payees.pop()
        } else {
            None
        };
        let first = group.into_iter().next().unwrap();
        result.push(DetectedOutput {
            recipient_address: first.recipient_address,
            payee_address,
            output_index: first.output_index,
            payment_outputs,
            txid: first.txid,
            pool,
            amount_zats,
            is_outgoing: first.is_outgoing,
            is_change: false,
            fee_zats: first.fee_zats,
            memo,
            status: first.status,
            blockheight: first.blockheight,
        });
    }
    result
}

fn scan_shielded_outputs(
    tx: &Transaction,
    view_keys: &[Wallet],
    effective_height: u32,
    txid: &str,
    status: Status,
    blockheight: Option<i64>,
) -> Vec<DetectedOutput> {
    crate::decrypt::decrypt_transaction(tx, view_keys, effective_height)
        .into_iter()
        .map(|output| shielded_to_detected_output(output, txid, status, blockheight))
        .collect()
}

fn scan_transparent_outputs(
    tx: &Transaction,
    t_index: &[(String, Vec<u8>)],
    txid: &str,
    status: Status,
    blockheight: Option<i64>,
) -> Vec<DetectedOutput> {
    let bundle = match tx.transparent_bundle() {
        Some(bundle) => bundle,
        None => return Vec::new(),
    };

    if t_index.is_empty() {
        return Vec::new();
    }

    let mut found = Vec::new();
    for (output_index, tx_out) in bundle.vout.iter().enumerate() {
        let script = &tx_out.script_pubkey().0.0;
        for (recipient_address, our_script) in t_index {
            if script.as_slice() == our_script.as_slice() {
                found.push(DetectedOutput {
                    recipient_address: recipient_address.clone(),
                    payee_address: tx_out
                        .recipient_address()
                        .map(|a| Address::Transparent(a).encode(&MainNetwork)),
                    output_index,
                    payment_outputs: Vec::new(),
                    txid: txid.to_owned(),
                    pool: "transparent".to_string(),
                    amount_zats: tx_out.value().into_u64() as i64,
                    is_outgoing: false,
                    is_change: false,
                    fee_zats: 0,
                    memo: None,
                    status,
                    blockheight,
                });
                break;
            }
        }
    }
    found
}

fn shielded_to_detected_output(
    output: DecryptedShieldedOutput,
    txid: &str,
    status: Status,
    blockheight: Option<i64>,
) -> DetectedOutput {
    DetectedOutput {
        recipient_address: output.recipient_address,
        payee_address: Some(output.payee_address),
        output_index: output.output_index,
        payment_outputs: Vec::new(),
        txid: txid.to_owned(),
        pool: output.pool.to_string(),
        amount_zats: output.amount_zats as i64,
        is_outgoing: output.is_outgoing,
        is_change: output.is_change,
        fee_zats: 0,
        memo: Some(output.memo),
        status,
        blockheight,
    }
}

pub fn text_memo(memo: &MemoBytes) -> Option<String> {
    match Memo::try_from(memo).ok()? {
        Memo::Text(text) => Some(text.to_string()),
        _ => None,
    }
}

/// Pre-derived transparent scripts for each view key, used for fast matching.
fn transparent_index(view_keys: &[Wallet]) -> Vec<(String, Vec<u8>)> {
    view_keys
        .iter()
        .filter_map(|wallet| {
            derive_transparent_script(&wallet.ufvk)
                .map(|script| (wallet.recipient_address.clone(), script))
        })
        .collect()
}

fn derive_transparent_script(ufvk: &UnifiedFullViewingKey) -> Option<Vec<u8>> {
    let account_pubkey = ufvk.p2pkh()?;
    let external_ivk = account_pubkey.derive_external_ivk().ok()?;
    let (address, _index) = external_ivk.default_address();
    Some(transparent_script_bytes(&address))
}

fn transparent_script_bytes(addr: &zcash_transparent::address::TransparentAddress) -> Vec<u8> {
    use zcash_transparent::address::TransparentAddress;
    match addr {
        TransparentAddress::PublicKeyHash(hash) => {
            let mut script = Vec::with_capacity(25);
            script.push(0x76); // OP_DUP
            script.push(0xa9); // OP_HASH160
            script.push(0x14); // push 20 bytes
            script.extend_from_slice(hash);
            script.push(0x88); // OP_EQUALVERIFY
            script.push(0xac); // OP_CHECKSIG
            script
        }
        TransparentAddress::ScriptHash(hash) => {
            let mut script = Vec::with_capacity(23);
            script.push(0xa9); // OP_HASH160
            script.push(0x14); // push 20 bytes
            script.extend_from_slice(hash);
            script.push(0x87); // OP_EQUAL
            script
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_keys::keys::UnifiedSpendingKey;
    use zcash_primitives::transaction::{Authorized, TransactionData, TxVersion};
    use zcash_protocol::value::Zatoshis;
    use zcash_transparent::bundle::{Authorized as TransparentAuthorized, Bundle, TxOut};
    use zip32::AccountId;

    const NU7_HEIGHT: u32 = 3_543_405;

    fn fixture(index: usize, change: bool, memo: MemoBytes, address: &str) -> DetectedOutput {
        DetectedOutput {
            recipient_address: "watched-wallet".into(),
            payee_address: Some(address.into()),
            output_index: index,
            payment_outputs: Vec::new(),
            txid: "test-tx".into(),
            pool: "ironwood".into(),
            amount_zats: if change { 900 } else { 100 },
            is_outgoing: true,
            is_change: change,
            fee_zats: 2000,
            memo: Some(memo),
            status: Status::Confirmed,
            blockheight: Some(1),
        }
    }

    #[test]
    fn change_cannot_hide_payment_memo_in_either_output_order() {
        let memo = MemoBytes::from_bytes(b"Congratulations! Prize payment.").unwrap();
        for reverse in [false, true] {
            let mut outputs = vec![
                fixture(0, true, MemoBytes::empty(), "change"),
                fixture(1, false, memo.clone(), "payee"),
            ];
            if reverse {
                outputs.reverse();
            }
            let summary = aggregate_outputs(outputs).pop().unwrap();
            assert_eq!(summary.amount_zats, 100);
            assert_eq!(summary.payee_address.as_deref(), Some("payee"));
            assert_eq!(
                summary.memo.as_ref().and_then(text_memo).as_deref(),
                Some("Congratulations! Prize payment.")
            );
            assert_eq!(summary.payment_outputs.len(), 1);
            assert_eq!(summary.payment_outputs[0]["output_index"], 1);
            assert_eq!(
                summary.payment_outputs[0]["memo_hex"],
                hex::encode(memo.as_array())
            );
        }
    }

    #[test]
    fn preserves_each_payee_amount_and_memo_for_multi_payment_transactions() {
        let summary = aggregate_outputs(vec![
            fixture(
                0,
                false,
                MemoBytes::from_bytes(b"first payment").unwrap(),
                "first",
            ),
            fixture(
                1,
                false,
                MemoBytes::from_bytes(b"second payment").unwrap(),
                "second",
            ),
            fixture(2, true, MemoBytes::empty(), "change"),
        ])
        .pop()
        .unwrap();
        assert_eq!(summary.amount_zats, 200);
        assert_eq!(summary.payee_address, None);
        assert_eq!(summary.payment_outputs.len(), 2);
        assert_eq!(summary.payment_outputs[0]["memo"], "first payment");
        assert_eq!(summary.payment_outputs[1]["memo"], "second payment");
        assert_eq!(summary.payment_outputs[1]["amount_zats"], 100);
    }

    #[test]
    fn non_text_payment_memo_is_preserved_losslessly() {
        let memo = MemoBytes::from_bytes(&[0xff, 1, 2, 3]).unwrap();
        let summary = aggregate_outputs(vec![fixture(0, false, memo.clone(), "payee")])
            .pop()
            .unwrap();
        assert_eq!(summary.memo, None);
        assert_eq!(summary.payment_outputs[0]["memo"], serde_json::Value::Null);
        assert_eq!(
            summary.payment_outputs[0]["memo_hex"],
            hex::encode(memo.as_array())
        );
    }

    #[test]
    fn mainnet_nu7_activation() {
        assert_eq!(
            BranchId::for_height(&MainNetwork, (NU7_HEIGHT - 1).into()),
            BranchId::Nu6_3,
        );
        assert_eq!(
            BranchId::for_height(&MainNetwork, NU7_HEIGHT.into()),
            BranchId::Nu7,
        );
        assert_eq!(u32::from(BranchId::Nu7), 0x7719_0ad9);
    }

    #[test]
    fn scans_transparent_payments_before_and_after_nu7() {
        let ufvk = UnifiedSpendingKey::from_seed(&MainNetwork, &[42; 32], AccountId::ZERO)
            .unwrap()
            .to_unified_full_viewing_key();
        let (address, _) = ufvk
            .p2pkh()
            .unwrap()
            .derive_external_ivk()
            .unwrap()
            .default_address();
        let wallet = Wallet {
            ufvk,
            recipient_address: "test-wallet".into(),
            reserve_table_name: "test_reserves".into(),
            birthday_height: None,
        };

        // Synthetic serialization fixtures, not consensus-valid transactions.
        for (branch, version, tip) in [
            (BranchId::Nu6_3, TxVersion::V6, NU7_HEIGHT - 2),
            (BranchId::Nu7, TxVersion::V5, NU7_HEIGHT),
            (BranchId::Nu7, TxVersion::V6, NU7_HEIGHT),
        ] {
            let transparent = Some(Bundle {
                vin: vec![],
                vout: vec![TxOut::new(
                    Zatoshis::from_u64(123_456).unwrap(),
                    address.script().into(),
                )],
                authorization: TransparentAuthorized,
            });
            let data = if version == TxVersion::V6 {
                TransactionData::<Authorized>::from_parts_v6(
                    branch,
                    0,
                    (tip + 120).into(),
                    transparent,
                    None,
                    None,
                    None,
                )
            } else {
                TransactionData::<Authorized>::from_parts(
                    version,
                    branch,
                    0,
                    (tip + 120).into(),
                    transparent,
                    None,
                    None,
                    None,
                )
            };
            let tx = data.freeze().unwrap();
            let mut bytes = vec![];
            tx.write(&mut bytes).unwrap();
            let outputs = scan_mempool_tx(&bytes, std::slice::from_ref(&wallet), tip).unwrap();
            assert_eq!(outputs.len(), 1);
            let output = &outputs[0];
            assert_eq!(output.recipient_address, wallet.recipient_address);
            assert_eq!(output.txid, tx.txid().to_string());
            assert_eq!(output.amount_zats, 123_456);
            assert_eq!(output.pool, "transparent");
            assert_eq!(output.status, Status::Mempool);
            assert_eq!(output.blockheight, None);
            assert!(!output.is_outgoing);
        }
    }
}
