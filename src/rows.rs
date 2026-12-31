//! Turns zecd's transactions into rows of the reserve tables.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use zcash_keys::address::{Address, UnifiedAddress};
use zcash_protocol::{
    consensus::MainNetwork,
    memo::{Memo, MemoBytes},
};
use zecd::wallet::read::{TxOutputRecord, TxRecord};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Mempool,
    Confirmed,
    Expired,
}

/// One row, minus the wallet's own address. The field names are the column names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub txid: String,
    pub is_outgoing: bool,
    pub status: Status,
    pub blockheight: Option<u32>,
    pub pool: String,
    pub amount_zats: i64,
    pub fee_zats: Option<i64>,
    pub memo: Option<String>,
    #[serde(default)]
    pub payee_address: Option<String>,
    #[serde(default)]
    pub payment_outputs: Option<Vec<Value>>,
}

impl Row {
    /// The columns that differ from `old`, for the dry run. Never the values: they are private.
    pub fn differs_from(&self, old: Option<&Row>) -> Vec<&'static str> {
        let Some(old) = old else {
            return vec!["new row"];
        };
        [
            ("status", self.status != old.status),
            ("blockheight", self.blockheight != old.blockheight),
            ("pool", self.pool != old.pool),
            ("amount_zats", self.amount_zats != old.amount_zats),
            ("fee_zats", self.fee_zats != old.fee_zats),
            ("memo", self.memo != old.memo),
            ("payee_address", self.payee_address != old.payee_address),
            (
                "payment_outputs",
                self.payment_outputs != old.payment_outputs,
            ),
        ]
        .into_iter()
        .filter_map(|(column, differs)| differs.then_some(column))
        .collect()
    }
}

struct Output {
    pool: &'static str,
    index: u32,
    amount: i64,
    address: Option<String>,
    memo: Option<MemoBytes>,
    /// Paid to an address of this wallet, as opposed to someone else or change.
    incoming: bool,
    change: bool,
}

/// The rows for one transaction as wallet `me` sees it: money in, money out, or both.
pub fn from_zecd(me: Uuid, tx: &TxRecord) -> Vec<Row> {
    let status = match tx.mined_height {
        Some(_) => Status::Confirmed,
        None if tx.expired_unmined => Status::Expired,
        None => Status::Mempool,
    };
    let outputs = tx.outputs.iter().map(|o| output(me, o)).collect();
    split_by_direction(outputs)
        .into_iter()
        .map(|(is_outgoing, summary)| Row {
            txid: tx.txid_hex.clone(),
            is_outgoing,
            status,
            blockheight: tx.mined_height,
            fee_zats: tx.fee_paid.and_then(|f| i64::try_from(f).ok()),
            ..summary
        })
        .collect()
}

fn output(me: Uuid, o: &TxOutputRecord) -> Output {
    let change = o.is_internal_change();
    Output {
        pool: pool_name(o.pool),
        index: o.output_index,
        amount: o.value,
        address: o.to_address.clone(),
        memo: o
            .memo
            .as_deref()
            .and_then(|m| MemoBytes::from_bytes(m).ok()),
        incoming: is_incoming(me, o.to_account, change),
        change,
    }
}

/// The database is shared, so the receiver may be another of our wallets.
fn is_incoming(me: Uuid, to_account: Option<Uuid>, change: bool) -> bool {
    to_account == Some(me) && !change
}

fn split_by_direction(outputs: Vec<Output>) -> Vec<(bool, Row)> {
    let (incoming, outgoing): (Vec<_>, Vec<_>) = outputs.into_iter().partition(|o| o.incoming);
    [(false, incoming), (true, outgoing)]
        .into_iter()
        .filter(|(_, outputs)| !outputs.is_empty())
        .map(|(is_outgoing, outputs)| (is_outgoing, summarize(&outputs)))
        .collect()
}

/// Sums the payments of one direction. Change counts towards `pool` only.
fn summarize(outputs: &[Output]) -> Row {
    let mut pools: Vec<_> = outputs.iter().map(|o| o.pool).collect();
    pools.sort_unstable();
    pools.dedup();

    let payments: Vec<_> = outputs
        .iter()
        .filter(|o| !o.change)
        .map(|o| {
            let payee = o.address.as_deref().and_then(|a| receiver(a, o.pool));
            (o, payee)
        })
        .collect();
    let mut payees: Vec<_> = payments.iter().filter_map(|(_, p)| p.clone()).collect();
    payees.sort();
    payees.dedup();

    Row {
        txid: String::new(),
        is_outgoing: false,
        status: Status::Mempool,
        blockheight: None,
        fee_zats: None,
        pool: pools.join("+"),
        amount_zats: payments.iter().map(|(o, _)| o.amount).sum(),
        memo: payments
            .iter()
            .find_map(|(o, _)| o.memo.as_ref().and_then(text_memo)),
        payee_address: if payees.len() == 1 {
            payees.pop()
        } else {
            None
        },
        payment_outputs: Some(
            payments
                .iter()
                .map(|(o, payee)| {
                    json!({
                        "pool": o.pool,
                        "output_index": o.index,
                        "payee_address": payee,
                        "amount_zats": o.amount,
                        "memo": o.memo.as_ref().and_then(text_memo),
                        "memo_hex": o.memo.as_ref().map(|m| hex::encode(m.as_array())),
                    })
                })
                .collect(),
        ),
    }
}

fn pool_name(pool: i64) -> &'static str {
    match pool {
        0 => "transparent",
        2 => "sapling",
        3 => "orchard",
        4 => "ironwood",
        _ => "unknown",
    }
}

/// Postgres text cannot hold NUL, so it is dropped here; `memo_hex` keeps every byte.
fn text_memo(memo: &MemoBytes) -> Option<String> {
    match Memo::try_from(memo).ok()? {
        Memo::Text(text) => Some(text.replace('\0', "")),
        _ => None,
    }
}

/// The part of `address` that was paid in `pool`, as an address of its own. The chain shows only
/// that receiver, never the full Unified Address the sender used.
fn receiver(address: &str, pool: &str) -> Option<String> {
    let address = match (Address::decode(&MainNetwork, address)?, pool) {
        (Address::Unified(ua), "orchard" | "ironwood") => Address::from(orchard_only(&ua)?),
        (Address::Unified(ua), "sapling") => Address::from(*ua.sapling()?),
        (Address::Unified(ua), "transparent") => Address::from(*ua.transparent()?),
        (other, _) => other,
    };
    Some(address.encode(&MainNetwork))
}

fn orchard_only(ua: &UnifiedAddress) -> Option<UnifiedAddress> {
    UnifiedAddress::from_receivers(Some(*ua.orchard()?), None, None, None, None)
}

/// Whether two addresses share the receiver that was paid. Amounts, labels or memos never match.
pub fn same_receiver(payee: &str, candidate: &str, pool: &str) -> bool {
    let payee = receiver(payee, pool);
    payee.is_some() && payee == receiver(candidate, pool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_keys::keys::{UnifiedAddressRequest, UnifiedSpendingKey};
    use zip32::AccountId;

    fn full_address(seed: u8) -> UnifiedAddress {
        UnifiedSpendingKey::from_seed(&MainNetwork, &[seed; 32], AccountId::ZERO)
            .unwrap()
            .to_unified_full_viewing_key()
            .default_address(UnifiedAddressRequest::AllAvailableKeys)
            .unwrap()
            .0
    }

    fn payment(index: u32, seed: u8, memo: &[u8]) -> Output {
        Output {
            pool: "ironwood",
            index,
            amount: 100,
            address: Some(full_address(seed).encode(&MainNetwork)),
            memo: Some(MemoBytes::from_bytes(memo).unwrap()),
            incoming: false,
            change: false,
        }
    }

    fn change(index: u32) -> Output {
        Output {
            amount: 900,
            memo: Some(MemoBytes::empty()),
            change: true,
            ..payment(index, 1, b"")
        }
    }

    #[test]
    fn change_is_not_a_payment_in_either_output_order() {
        for (a, b) in [(0, 1), (1, 0)] {
            let mut outputs = vec![change(a), payment(b, 42, b"Congratulations!")];
            outputs.sort_by_key(|o| o.index);
            let row = summarize(&outputs);
            assert_eq!(row.amount_zats, 100);
            assert_eq!(row.memo.as_deref(), Some("Congratulations!"));
            let payee = orchard_only(&full_address(42)).unwrap();
            assert_eq!(row.payee_address, Some(payee.encode(&MainNetwork)));
            let payments = row.payment_outputs.unwrap();
            assert_eq!(payments.len(), 1);
            assert_eq!(payments[0]["output_index"], b);
        }
    }

    #[test]
    fn several_payees_keep_their_own_amounts_and_memos() {
        let row = summarize(&[
            payment(0, 42, b"first"),
            payment(1, 43, b"second"),
            change(2),
        ]);
        assert_eq!(row.amount_zats, 200);
        assert_eq!(row.payee_address, None);
        let payments = row.payment_outputs.unwrap();
        assert_eq!(payments[0]["memo"], "first");
        assert_eq!(payments[1]["memo"], "second");
        assert_eq!(payments[1]["amount_zats"], 100);
    }

    #[test]
    fn non_text_memo_is_kept_as_hex() {
        let row = summarize(&[payment(0, 42, &[0xff, 1, 2, 3])]);
        assert_eq!(row.memo, None);
        let hex = row.payment_outputs.unwrap()[0]["memo_hex"].clone();
        let hex = hex.as_str().unwrap();
        assert!(hex.starts_with("ff010203") && hex.len() == 1024);
    }

    #[test]
    fn a_transfer_between_our_wallets_is_incoming_only_for_the_receiver() {
        let (sender, receiver) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert!(!is_incoming(sender, Some(receiver), false));
        assert!(is_incoming(receiver, Some(receiver), false));
        assert!(!is_incoming(sender, Some(sender), true));
        assert!(!is_incoming(sender, None, false));
    }

    #[test]
    fn paying_yourself_gives_one_row_each_way() {
        let to_self = Output {
            incoming: true,
            ..payment(0, 1, b"note to self")
        };
        let rows = split_by_direction(vec![to_self, change(1)]);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].0, rows[0].1.amount_zats), (false, 100));
        assert_eq!((rows[1].0, rows[1].1.amount_zats), (true, 0));
    }

    #[test]
    fn receiver_matches_the_full_address_and_rejects_other_wallets() {
        let full = full_address(42).encode(&MainNetwork);
        let other = full_address(43).encode(&MainNetwork);
        for pool in ["orchard", "ironwood", "sapling"] {
            let paid = receiver(&full, pool).unwrap();
            assert_ne!(paid, full);
            assert!(same_receiver(&paid, &full, pool));
            assert!(!same_receiver(&paid, &other, pool));
        }
        let paid = receiver(&full, "ironwood").unwrap();
        assert!(!same_receiver(&paid, &full, "sapling"));
    }
}
