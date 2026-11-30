//! A colored UTXO the wallet saw in the mempool whose tx is then replaced (RBF) before it
//! confirms. The replacement is built by the funder, not by the wallet.

use super::*;

/// `bitcoin-cli` on the `miner` wallet of the regtest node.
fn miner_cli(args: &[&str]) -> String {
    let output = Command::new("docker")
        .stdin(Stdio::null())
        .arg("compose")
        .args(bitcoin_cli())
        .arg("-rpcwallet=miner")
        .args(args)
        .output()
        .expect("failed to call bitcoin-cli");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// A confirmed coin of the miner wallet: (txid, vout).
fn miner_coin(btc: &str) -> (String, u64) {
    let address = miner_cli(&["getnewaddress"]);
    let txid = miner_cli(&["sendtoaddress", &address, btc]);
    mine(false);
    let tx: Value = serde_json::from_str(&miner_cli(&["gettransaction", &txid])).unwrap();
    let vout = tx["details"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["category"] == "receive" && d["address"] == address.as_str())
        .expect("the coin output")["vout"]
        .as_u64()
        .unwrap();
    (txid, vout)
}

/// Broadcasts a miner tx that spends `coin` to `outputs` (address, BTC) in order, signalling RBF.
fn miner_send(coin: &(String, u64), outputs: &[(&str, &str)]) -> String {
    let inputs = format!(
        r#"[{{"txid":"{}","vout":{},"sequence":4294967293}}]"#,
        coin.0, coin.1
    );
    let outputs: Vec<String> = outputs
        .iter()
        .map(|(address, btc)| format!(r#"{{"{address}":{btc}}}"#))
        .collect();
    let raw = miner_cli(&[
        "createrawtransaction",
        &inputs,
        &format!("[{}]", outputs.join(",")),
    ]);
    let signed: Value =
        serde_json::from_str(&miner_cli(&["signrawtransactionwithwallet", &raw])).unwrap();
    miner_cli(&["sendrawtransaction", signed["hex"].as_str().unwrap()])
}

/// The address of one of the wallet's colored UTXOs.
fn colored_address(party: &SinglesigParty) -> String {
    let utxo = party
        .wallet
        .bdk_wallet()
        .list_unspent()
        .find(|u| u.keychain == KeychainKind::External)
        .expect("a colored UTXO");
    BdkAddress::from_script(&utxo.txout.script_pubkey, BdkNetwork::Regtest)
        .unwrap()
        .to_string()
}

/// The full sync of both keychains a long-running service does on its refresh loop.
fn full_sync(party: &mut SinglesigParty) {
    party.sync(SyncOptions {
        keychain: SyncKeychain::Colored,
        strategy: SyncStrategy::FullSync,
    });
    party.sync(SyncOptions {
        keychain: SyncKeychain::Vanilla {
            lookback: INDEXER_SYNC_LOOKBACK as u32,
        },
        strategy: SyncStrategy::FullSync,
    });
}

fn bdk_has_unspent(party: &SinglesigParty, outpoint: &Outpoint) -> bool {
    party
        .wallet
        .bdk_wallet()
        .list_unspent()
        .any(|u| u.outpoint.to_string() == outpoint.to_string())
}

/// Syncs until the wallet DB holds `outpoint`.
fn sync_until_seen(party: &mut SinglesigParty, outpoint: &Outpoint) -> DbTxo {
    for _ in 0..60 {
        full_sync(party);
        if let Some(txo) = party.db_txo(outpoint) {
            return txo;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    panic!("the wallet never saw {outpoint}");
}

/// The funder pays a colored address, the wallet syncs while the TX is unconfirmed, then the
/// funder replaces it (RBF) and gets the replacement mined. Returns the wallet, the output the
/// first TX paid, its DB row as first seen, and the replacement's txid.
fn received_then_replaced(replacement_pays_us: bool) -> (SinglesigParty, Outpoint, DbTxo, String) {
    initialize();
    let mut party = get_funded_party!();
    let colored = colored_address(&party);
    let elsewhere = miner_cli(&["getnewaddress"]);
    let coin = miner_coin("0.001");

    let first = miner_send(&coin, &[(&colored, "0.00005"), (&elsewhere, "0.00094")]);
    let received = Outpoint {
        txid: first.clone(),
        vout: 0,
    };
    let seen = sync_until_seen(&mut party, &received);
    assert!(seen.exists && !seen.spent);

    let replacement = if replacement_pays_us {
        miner_send(&coin, &[(&colored, "0.0000033"), (&elsewhere, "0.0008967")])
    } else {
        miner_send(&coin, &[(&elsewhere, "0.0009")])
    };
    mine(false);
    assert!(
        miner_cli(&["gettxout", &first, "0"]).is_empty(),
        "the first TX is gone"
    );
    full_sync(&mut party);
    (party, received, seen, replacement)
}

/// The replacement pays elsewhere: the wallet drops the output the replaced TX paid.
#[cfg(feature = "electrum")]
#[test]
#[serial]
fn drops_a_receive_replaced_by_a_tx_paying_elsewhere() {
    let (mut party, received, _, _) = received_then_replaced(false);

    assert!(party.db_txo(&received).is_none());
    assert!(!bdk_has_unspent(&party, &received));
    party.go_online_result(false, None).unwrap();
}

/// The replacement pays the same colored address: the wallet drops the replaced output, keeps
/// the new one, and goes online, also after being reopened.
#[cfg(feature = "electrum")]
#[test]
#[serial]
fn drops_a_receive_replaced_by_a_tx_paying_the_same_address() {
    let (mut party, received, _, replacement) = received_then_replaced(true);

    assert!(party.db_txo(&received).is_none());
    let new = Outpoint {
        txid: replacement,
        vout: 0,
    };
    let txo = party.db_txo(&new).expect("the replacement's output");
    assert!(txo.exists && !txo.spent);
    party.go_online_result(false, None).unwrap();

    let wallet_data = party.wallet.get_wallet_data();
    let keys = party.wallet.get_keys();
    drop(party);
    let mut reopened = offline_party!(Wallet::new(wallet_data, keys).unwrap());
    reopened.go_online_result(false, None).unwrap();
}

/// A wallet whose DB still holds a replaced receive, as one synced before this check existed:
/// going online drops it instead of failing the consistency check.
#[cfg(feature = "electrum")]
#[test]
#[serial]
fn a_wallet_holding_a_replaced_receive_recovers_on_go_online() {
    let (mut party, received, seen, _) = received_then_replaced(true);
    let mut stale: DbTxoActMod = seen.into();
    stale.idx = ActiveValue::NotSet;
    let txn = party.wallet.database().begin_transaction().unwrap();
    txn.set_txo(stale).unwrap();
    txn.commit().unwrap();
    assert!(party.db_txo(&received).is_some());

    party.go_online_result(false, None).unwrap();
    assert!(party.db_txo(&received).is_none());
}
