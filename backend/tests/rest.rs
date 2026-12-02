//! Tests for the serde structs the REST client parses Bitcoin Core's block
//! JSON into.

use mainnet_observer_backend::rest::{Block, ScriptPubkeyType};

// --- ScriptPubkeyType ------------------------------------------------------

fn script_type(name: &str) -> ScriptPubkeyType {
    serde_json::from_str(&format!("\"{}\"", name)).expect("script type")
}

#[test]
fn script_pubkey_type_knows_every_type_core_emits() {
    // The list Bitcoin Core's GetTxnOutputType() can return, as of v29.
    assert_eq!(script_type("nonstandard"), ScriptPubkeyType::Nonstandard);
    assert_eq!(script_type("pubkey"), ScriptPubkeyType::Pubkey);
    assert_eq!(script_type("pubkeyhash"), ScriptPubkeyType::PubkeyHash);
    assert_eq!(script_type("scripthash"), ScriptPubkeyType::ScriptHash);
    assert_eq!(script_type("multisig"), ScriptPubkeyType::MultiSig);
    assert_eq!(script_type("nulldata"), ScriptPubkeyType::NullData);
    assert_eq!(
        script_type("witness_v0_keyhash"),
        ScriptPubkeyType::Witness_v0_KeyHash
    );
    assert_eq!(
        script_type("witness_v0_scripthash"),
        ScriptPubkeyType::Witness_v0_ScriptHash
    );
    assert_eq!(
        script_type("witness_v1_taproot"),
        ScriptPubkeyType::Witness_v1_Taproot
    );
    assert_eq!(
        script_type("witness_unknown"),
        ScriptPubkeyType::Witness_Unknown
    );
    assert_eq!(script_type("anchor"), ScriptPubkeyType::Anchor);
}

/// A script type a future Bitcoin Core might emit must not fail the whole
/// block: it becomes `Unknown`.
#[test]
fn script_pubkey_type_falls_back_to_unknown() {
    assert_eq!(
        script_type("witness_v2_something"),
        ScriptPubkeyType::Unknown
    );
    assert_eq!(script_type(""), ScriptPubkeyType::Unknown);
    assert_eq!(script_type("ANCHOR"), ScriptPubkeyType::Unknown);

    let block: Block = serde_json::from_str(&block_json_with_script_type("witness_v2_something"))
        .expect("a block with an unknown script type should still parse");
    assert_eq!(
        block.txdata[0].output[0].script_pub_key.type_,
        ScriptPubkeyType::Unknown
    );
}

// --- helpers ---------------------------------------------------------------

/// A block with one transaction whose single output has the given script
/// type, along with a good number of fields the `Block` struct doesn't parse.
fn block_json_with_script_type(script_type: &str) -> String {
    format!(
        r#"{{
            "hash":"0000000000000000000000000000000000000000000000000000000000000abc",
            "confirmations":17,
            "height":800000,
            "version":536870912,
            "versionHex":"20000000",
            "merkleroot":"4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b",
            "time":1690000000,
            "mediantime":1689999000,
            "nonce":42,
            "bits":"170594db",
            "target":"0000000000000000000594db0000000000000000000000000000000000000000",
            "difficulty":52278304845.59,
            "chainwork":"00000000000000000000000000000000000000004f0d1f2b3c4d5e6f70819200",
            "nTx":1,
            "previousblockhash":"0000000000000000000000000000000000000000000000000000000000000abb",
            "strippedsize":249,
            "size":285,
            "weight":1032,
            "tx":[{}],
            "somethingfromthefuture":{{"nested":[1,2,3]}}
        }}"#,
        transaction_json_with_script_type(&[4294967295], script_type)
    )
}

fn transaction_json_with_script_type(sequences: &[u32], script_type: &str) -> String {
    let inputs: Vec<String> = sequences
        .iter()
        .map(|sequence| {
            format!(
                r#"{{"coinbase":"03ae840500","sequence":{},"txinwitness":["0000000000000000000000000000000000000000000000000000000000000000"]}}"#,
                sequence
            )
        })
        .collect();
    format!(
        r#"{{
            "txid":"4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b",
            "hash":"4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b",
            "version":2,
            "size":285,
            "vsize":258,
            "weight":1032,
            "locktime":0,
            "vin":[{}],
            "vout":[{{
                "value":6.25005000,
                "n":0,
                "scriptPubKey":{{
                    "asm":"OP_DUP OP_HASH160",
                    "desc":"addr(bc1q)#checksum",
                    "hex":"76a914751e76e8199196d454941c45d1b3a323f1433bd688ac",
                    "address":"1BgGZ9tcN4rm9KBzDn7KprQz87SZ26SAMH",
                    "type":"{}"
                }}
            }}],
            "hex":"02000000010000"
        }}"#,
        inputs.join(","),
        script_type
    )
}
