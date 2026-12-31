//! Turns zecd's transactions into rows of the reserve tables.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;
use zcash_protocol::memo::{Memo, MemoBytes};
use zecd::{
    address::single_receiver_for_pool,
    network::ZNetwork,
    wallet::read::{TxOutputRecord, TxRecord},
};

/// Full addresses by each receiver they contain. The chain shows only the receiver that was paid.
pub type AddressBook = HashMap<String, Vec<String>>;

pub fn address_book(addresses: Vec<String>) -> AddressBook {
    let mut book = AddressBook::new();
    for full in addresses {
        // Ironwood (4) pays the Orchard receiver (3).
        for paid in [0, 2, 3]
            .into_iter()
            .filter_map(|pool| receiver(&full, pool))
        {
            book.entry(paid).or_default().push(full.clone());
        }
    }
    book
}

/// One row, minus the wallet's own address. The field names are the column names.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Row {
    pub txid: String,
    pub is_outgoing: bool,
    pub status: &'static str,
    pub blockheight: Option<u32>,
    pub pool: String,
    pub amount_zats: i64,
    pub fee_zats: Option<u64>,
    pub memo: Option<String>,
    pub payee_address: Option<String>,
    pub payment_outputs: Vec<Value>,
}

/// The parts of a zecd output we use. zecd's own type cannot be built in tests.
struct Output {
    pool: i64,
    index: u32,
    amount: i64,
    address: Option<String>,
    memo: Option<Vec<u8>>,
    /// Paid to an address of this wallet, as opposed to someone else or change.
    incoming: bool,
    change: bool,
}

impl Output {
    fn new(me: Uuid, o: &TxOutputRecord) -> Self {
        let change = o.is_internal_change();
        Output {
            pool: o.pool,
            index: o.output_index,
            amount: o.value,
            address: o.to_address.clone(),
            memo: o.memo.clone(),
            incoming: is_incoming(me, o.to_account, change),
            change,
        }
    }

    fn memo_bytes(&self) -> Option<MemoBytes> {
        MemoBytes::from_bytes(self.memo.as_ref()?).ok()
    }
}

/// The database is shared, so the receiver may be another of our wallets.
fn is_incoming(me: Uuid, to_account: Option<Uuid>, change: bool) -> bool {
    to_account == Some(me) && !change
}

/// The rows for one transaction as wallet `me` sees it: money in, money out, or both.
pub fn from_zecd(me: Uuid, tx: &TxRecord, book: &AddressBook) -> Vec<Row> {
    let status = match tx.mined_height {
        Some(_) => "confirmed",
        None if tx.expired_unmined => "expired",
        None => "mempool",
    };
    let outputs = tx.outputs.iter().map(|o| Output::new(me, o)).collect();
    split(outputs, book)
        .into_iter()
        .map(|row| Row {
            txid: tx.txid_hex.clone(),
            status,
            blockheight: tx.mined_height,
            fee_zats: tx.fee_paid,
            ..row
        })
        .collect()
}

fn split(outputs: Vec<Output>, book: &AddressBook) -> Vec<Row> {
    let (incoming, outgoing): (Vec<_>, Vec<_>) = outputs.into_iter().partition(|o| o.incoming);
    [(false, incoming), (true, outgoing)]
        .into_iter()
        .filter(|(_, outputs)| !outputs.is_empty())
        .map(|(is_outgoing, outputs)| Row {
            is_outgoing,
            ..summarize(&outputs, book)
        })
        .collect()
}

/// Sums the payments of one direction. Change counts towards `pool` only.
fn summarize(outputs: &[Output], book: &AddressBook) -> Row {
    let mut pools: Vec<_> = outputs.iter().map(|o| pool_name(o.pool)).collect();
    pools.sort_unstable();
    pools.dedup();

    let paid = || outputs.iter().filter(|o| !o.change);
    let mut payees: Vec<_> = paid().filter_map(payee).collect();
    payees.sort();
    payees.dedup();

    Row {
        pool: pools.join("+"),
        amount_zats: paid().map(|o| o.amount).sum(),
        memo: paid().find_map(text_memo),
        payee_address: payees.pop().filter(|_| payees.is_empty()),
        payment_outputs: paid().map(|o| payment(o, book)).collect(),
        ..Row::default()
    }
}

fn payment(o: &Output, book: &AddressBook) -> Value {
    let payee = payee(o);
    let aliases = payee.as_ref().and_then(|payee| book.get(payee));
    json!({
        "pool": pool_name(o.pool),
        "output_index": o.index,
        "payee_address": payee,
        "payee_aliases": aliases.map_or(&[][..], Vec::as_slice),
        "amount_zats": o.amount,
        "memo": text_memo(o),
        "memo_hex": o.memo_bytes().map(|m| hex::encode(m.as_array())),
    })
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

fn payee(o: &Output) -> Option<String> {
    receiver(o.address.as_deref()?, o.pool)
}

/// The chain shows only the receiver that was paid, never the full address the sender used.
fn receiver(address: &str, pool: i64) -> Option<String> {
    single_receiver_for_pool(&ZNetwork::Main, address, pool)
}

/// Postgres text cannot hold NUL, so it is dropped here; `memo_hex` keeps every byte.
fn text_memo(o: &Output) -> Option<String> {
    match Memo::try_from(o.memo_bytes()?).ok()? {
        Memo::Text(text) => Some(text.replace('\0', "")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_keys::{
        address::UnifiedAddress,
        keys::{UnifiedAddressRequest, UnifiedSpendingKey},
    };
    use zcash_protocol::consensus::MainNetwork;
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
            pool: 4,
            index,
            amount: 100,
            address: Some(full_address(seed).encode(&MainNetwork)),
            memo: Some(memo.to_vec()),
            incoming: false,
            change: false,
        }
    }

    fn change(index: u32) -> Output {
        Output {
            amount: 900,
            memo: None,
            change: true,
            ..payment(index, 1, b"")
        }
    }

    #[test]
    fn change_is_not_a_payment_in_either_output_order() {
        for (a, b) in [(0, 1), (1, 0)] {
            let mut outputs = vec![change(a), payment(b, 42, b"Congratulations!")];
            outputs.sort_by_key(|o| o.index);
            let row = summarize(&outputs, &AddressBook::new());
            assert_eq!(row.amount_zats, 100);
            assert_eq!(row.memo.as_deref(), Some("Congratulations!"));
            let full = full_address(42).encode(&MainNetwork);
            assert_eq!(row.payee_address, receiver(&full, 4));
            assert_ne!(row.payee_address, Some(full));
            let payments = row.payment_outputs;
            assert_eq!(payments.len(), 1);
            assert_eq!(payments[0]["output_index"], b);
        }
    }

    #[test]
    fn several_payees_keep_their_own_amounts_and_memos() {
        let row = summarize(
            &[
                payment(0, 42, b"first"),
                payment(1, 43, b"second"),
                change(2),
            ],
            &AddressBook::new(),
        );
        assert_eq!(row.amount_zats, 200);
        assert_eq!(row.payee_address, None);
        let payments = row.payment_outputs;
        assert_eq!(payments[0]["memo"], "first");
        assert_eq!(payments[1]["memo"], "second");
        assert_eq!(payments[1]["amount_zats"], 100);
    }

    #[test]
    fn non_text_memo_is_kept_as_hex() {
        let row = summarize(&[payment(0, 42, &[0xff, 1, 2, 3])], &AddressBook::new());
        assert_eq!(row.memo, None);
        let hex = row.payment_outputs[0]["memo_hex"].clone();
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
        let rows = split(vec![to_self, change(1)], &AddressBook::new());
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].is_outgoing, rows[0].amount_zats), (false, 100));
        assert_eq!((rows[1].is_outgoing, rows[1].amount_zats), (true, 0));
    }

    #[test]
    fn address_book_matches_only_the_wallet_that_was_paid() {
        let full = full_address(42).encode(&MainNetwork);
        let other = full_address(43).encode(&MainNetwork);
        let book = address_book(vec![full.clone(), other]);
        for pool in [2, 3, 4] {
            let mut paid = payment(0, 42, b"");
            // The chain shows only the receiver, not the full address.
            paid.address = receiver(&full, pool);
            paid.pool = pool;
            let row = summarize(&[paid], &book);
            assert_eq!(row.payment_outputs[0]["payee_aliases"], json!([full]));
        }
    }
}
