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

/// The parts of a zecd output we use.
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
