//! TreeKEM (RFC 9420 §7.4–7.6): path secrets, filtered direct path, generating an UpdatePath,
//! applying it to the tree (with the parent hash chain) and decrypting it as a recipient.
//!
//! Order matters: the encryption context is the GroupContext carrying the tree hash **after** the
//! path is applied. So the recipient first applies the path to the tree, then decrypts.

use std::collections::HashMap;
use std::fmt;

use rand_core::{OsRng, RngCore};

use crate::crypto::{self, NH};
use crate::hpke;
use crate::mls::{HpkeCiphertext, LeafNode, LeafNodeSource, UpdatePath, UpdatePathNode};
use crate::protection::{self, ProtectionError};
use crate::ratchet::{Node, ParentNode, RatchetTree};
use crate::tree;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeKemError {
    /// The UpdatePath node count does not match the filtered direct path.
    PathLength {
        expected: usize,
        got: usize,
    },
    /// The leaf source is not commit, or its parent hash differs from the computed one.
    LeafParentHash,
    LeafSignature(ProtectionError),
    /// The number of encrypted path secrets does not match the copath resolution.
    CiphertextCount,
    /// The recipient does not hold the private key of the relevant node.
    NoPrivateKey,
    /// The public key derived from the decrypted path secret differs from the one in the UpdatePath.
    PublicKeyMismatch,
    Hpke(hpke::HpkeError),
    /// The recipient is the sender itself.
    RecipientIsSender,
}

impl fmt::Display for TreeKemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for TreeKemError {}

/// §4.1.2 filtered direct path: nodes whose copath child has an empty resolution are dropped.
/// `excluded` (leaves added in this commit) are removed from the resolution.
pub fn filtered_direct_path(rtree: &RatchetTree, leaf: u32, excluded: &[u32]) -> Vec<u32> {
    let n = rtree.leaf_count();
    let mut child = tree::leaf_to_node(leaf);
    let mut path = Vec::new();
    for p in tree::direct_path(child, n) {
        let sibling = tree::sibling(child, n).expect("below the root there is a sibling");
        if !resolution_excluding(rtree, sibling, excluded).is_empty() {
            path.push(p);
        }
        child = p;
    }
    path
}

fn resolution_excluding(rtree: &RatchetTree, x: u32, excluded: &[u32]) -> Vec<u32> {
    rtree
        .resolution(x)
        .into_iter()
        .filter(|d| !(d % 2 == 0 && excluded.contains(&(d / 2))))
        .collect()
}

/// The child of node `p` that does not contain node `below` (the copath side).
fn other_child(p: u32, below: u32) -> u32 {
    let left = tree::left(p).expect("parent node");
    let right = tree::right(p).expect("parent node");
    if below < p { right } else { left }
}

fn next_path_secret(path_secret: &[u8]) -> [u8; NH] {
    crypto::derive_secret(path_secret, b"path")
}

/// Node key pair from a path secret.
pub fn node_key_pair(path_secret: &[u8]) -> ([u8; hpke::NSK], Vec<u8>) {
    hpke::derive_key_pair(&crypto::derive_secret(path_secret, b"node"))
        .expect("derivation does not fail")
}

/// Result of placing the path: the expected parent hash of the sender's leaf.
fn place_path(
    rtree: &mut RatchetTree,
    sender: u32,
    path_nodes: &[u32],
    public_keys: &[Vec<u8>],
) -> Vec<u8> {
    let n = rtree.leaf_count();
    let leaf_d = tree::leaf_to_node(sender);
    for p in tree::direct_path(leaf_d, n) {
        rtree.nodes[p as usize] = None;
    }
    for (p, key) in path_nodes.iter().zip(public_keys) {
        rtree.nodes[*p as usize] = Some(Node::Parent(ParentNode {
            encryption_key: key.clone(),
            parent_hash: vec![],
            unmerged_leaves: vec![],
        }));
    }
    // Parent hashes top down: the topmost is empty; the ones below are the ParentHash of the one
    // above.
    let compute_parent_hash = |rtree: &RatchetTree, upper: u32, below: u32| -> Vec<u8> {
        let Some(Node::Parent(p)) = rtree.node(upper) else {
            unreachable!("a path node is a parent node")
        };
        let sibling = other_child(upper, below);
        RatchetTree::parent_hash(p, &rtree.node_tree_hash(sibling, &p.unmerged_leaves)).to_vec()
    };
    for i in (0..path_nodes.len()).rev() {
        let hash = if i + 1 == path_nodes.len() {
            vec![]
        } else {
            compute_parent_hash(rtree, path_nodes[i + 1], path_nodes[i])
        };
        if let Some(Node::Parent(p)) = &mut rtree.nodes[path_nodes[i] as usize] {
            p.parent_hash = hash;
        }
    }
    match path_nodes.first() {
        Some(&first) => compute_parent_hash(rtree, first, leaf_d),
        None => vec![],
    }
}

/// Applies a received UpdatePath to the tree: verifies the leaf's parent hash and signature.
/// The filtered path it returns is needed for decryption.
pub fn apply_path(
    rtree: &mut RatchetTree,
    sender: u32,
    path: &UpdatePath,
    group_id: &[u8],
    excluded: &[u32],
) -> Result<Vec<u32>, TreeKemError> {
    let fp = filtered_direct_path(rtree, sender, excluded);
    if fp.len() != path.nodes.len() {
        return Err(TreeKemError::PathLength {
            expected: fp.len(),
            got: path.nodes.len(),
        });
    }
    let keys: Vec<Vec<u8>> = path
        .nodes
        .iter()
        .map(|d| d.encryption_key.clone())
        .collect();
    let expected = place_path(rtree, sender, &fp, &keys);
    match &path.leaf_node.source {
        LeafNodeSource::Commit { parent_hash } if *parent_hash == expected => {}
        _ => return Err(TreeKemError::LeafParentHash),
    }
    protection::verify_leaf(&path.leaf_node, Some((group_id, sender)))
        .map_err(TreeKemError::LeafSignature)?;
    rtree.nodes[tree::leaf_to_node(sender) as usize] = Some(Node::Leaf(path.leaf_node.clone()));
    Ok(fp)
}

/// The secrets of a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSecrets {
    /// (node, path secret), from the lowest common ancestor learned by the recipient to the root.
    pub nodes: Vec<(u32, [u8; NH])>,
    pub commit_secret: [u8; NH],
}

/// The private keys a recipient knows: node index → HPKE private key.
pub type PrivateKeys = HashMap<u32, Vec<u8>>;

/// Decrypts the path secret as leaf `recipient` in the applied (merged) tree.
/// `group_context`: the GroupContext bytes with the new tree hash.
#[allow(clippy::too_many_arguments)]
pub fn decrypt_path(
    rtree: &RatchetTree,
    sender: u32,
    filtered: &[u32],
    path: &UpdatePath,
    recipient: u32,
    private: &PrivateKeys,
    group_context: &[u8],
    excluded: &[u32],
) -> Result<PathSecrets, TreeKemError> {
    if recipient == sender {
        return Err(TreeKemError::RecipientIsSender);
    }
    let recipient_d = tree::leaf_to_node(recipient);
    let sender_d = tree::leaf_to_node(sender);
    // Lowest common ancestor: the first node on the filtered path whose subtree contains the
    // recipient.
    let (i, ancestor) = filtered
        .iter()
        .enumerate()
        .find(|&(_, &p)| in_subtree(p, recipient_d))
        .map(|(i, &p)| (i, p))
        .ok_or(TreeKemError::NoPrivateKey)?;
    let sibling = other_child(ancestor, sender_d);
    let res = resolution_excluding(rtree, sibling, excluded);
    let node = &path.nodes[i];
    if node.encrypted_path_secrets.len() != res.len() {
        return Err(TreeKemError::CiphertextCount);
    }
    let (pos, key) = res
        .iter()
        .enumerate()
        .find_map(|(k, d)| private.get(d).map(|a| (k, a)))
        .ok_or(TreeKemError::NoPrivateKey)?;
    let s = &node.encrypted_path_secrets[pos];
    let first = crypto::decrypt_with_label(
        key,
        b"UpdatePathNode",
        group_context,
        &s.kem_output,
        &s.ciphertext,
    )
    .map_err(TreeKemError::Hpke)?;
    let mut secret: [u8; NH] = first
        .try_into()
        .map_err(|_| TreeKemError::PublicKeyMismatch)?;
    let mut nodes = Vec::new();
    for (k, &p) in filtered.iter().enumerate().skip(i) {
        if k > i {
            secret = next_path_secret(&secret);
        }
        if node_key_pair(&secret).1 != path.nodes[k].encryption_key {
            return Err(TreeKemError::PublicKeyMismatch);
        }
        nodes.push((p, secret));
    }
    Ok(PathSecrets {
        nodes,
        commit_secret: next_path_secret(&secret),
    })
}

fn in_subtree(upper: u32, x: u32) -> bool {
    let k = tree::level(upper);
    let half = (1u32 << k) - 1;
    (upper - half..=upper + half).contains(&x)
}

/// The path generated by the sender.
pub struct GeneratedPath {
    pub path: UpdatePath,
    pub secrets: PathSecrets,
    /// The HPKE private key of the new leaf.
    pub leaf_private: [u8; hpke::NSK],
    pub filtered: Vec<u32>,
}

/// §7.5 generates an UpdatePath and applies it to the tree. `leaf` is the template of the new leaf
/// (encryption key, source and signature are filled in here). `group_context` produces the
/// GroupContext bytes from the new tree hash.
pub fn generate_path(
    rtree: &mut RatchetTree,
    sender: u32,
    mut leaf: LeafNode,
    signature_private: &[u8],
    group_id: &[u8],
    excluded: &[u32],
    group_context: impl FnOnce(&[u8; NH]) -> Vec<u8>,
) -> Result<GeneratedPath, TreeKemError> {
    let fp = filtered_direct_path(rtree, sender, excluded);
    let (leaf_private, leaf_public) = hpke::generate_key_pair();

    let mut secrets = Vec::with_capacity(fp.len());
    let mut s = [0u8; NH];
    OsRng.fill_bytes(&mut s);
    for (k, &p) in fp.iter().enumerate() {
        if k > 0 {
            s = next_path_secret(&s);
        }
        secrets.push((p, s));
    }
    let commit_secret = match secrets.last() {
        Some((_, last)) => next_path_secret(last),
        None => [0u8; NH],
    };
    let keys: Vec<(Vec<u8>, Vec<u8>)> = secrets
        .iter()
        .map(|(_, s)| {
            let (sk, pk) = node_key_pair(s);
            (sk.to_vec(), pk)
        })
        .collect();
    let public: Vec<Vec<u8>> = keys.iter().map(|(_, a)| a.clone()).collect();

    let parent_hash = place_path(rtree, sender, &fp, &public);
    leaf.encryption_key = leaf_public;
    leaf.source = LeafNodeSource::Commit { parent_hash };
    protection::sign_leaf(&mut leaf, signature_private, Some((group_id, sender)))
        .map_err(TreeKemError::LeafSignature)?;
    rtree.nodes[tree::leaf_to_node(sender) as usize] = Some(Node::Leaf(leaf.clone()));

    let context = group_context(&rtree.tree_hash());
    let sender_d = tree::leaf_to_node(sender);
    let mut nodes = Vec::with_capacity(fp.len());
    for (k, &p) in fp.iter().enumerate() {
        let below = if k == 0 { sender_d } else { fp[k - 1] };
        let sibling = other_child(p, below);
        let mut ciphertexts = Vec::new();
        for d in resolution_excluding(rtree, sibling, excluded) {
            let target = match rtree.node(d) {
                Some(Node::Leaf(l)) => &l.encryption_key,
                Some(Node::Parent(u)) => &u.encryption_key,
                None => unreachable!("a resolution contains no blank node"),
            };
            let (kem, ct) =
                crypto::encrypt_with_label(target, b"UpdatePathNode", &context, &secrets[k].1)
                    .map_err(TreeKemError::Hpke)?;
            ciphertexts.push(HpkeCiphertext {
                kem_output: kem,
                ciphertext: ct,
            });
        }
        nodes.push(UpdatePathNode {
            encryption_key: public[k].clone(),
            encrypted_path_secrets: ciphertexts,
        });
    }
    Ok(GeneratedPath {
        path: UpdatePath {
            leaf_node: leaf,
            nodes,
        },
        secrets: PathSecrets {
            nodes: secrets,
            commit_secret,
        },
        leaf_private,
        filtered: fp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mls::{GroupContext, SUITE_P256};
    use crate::tls::Tls;
    use serde_json::Value;

    fn h(v: &Value) -> Vec<u8> {
        let s = v.as_str().unwrap();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn context(v: &Value, tree_hash: &[u8]) -> Vec<u8> {
        GroupContext {
            cipher_suite: SUITE_P256,
            group_id: h(&v["group_id"]),
            epoch: v["epoch"].as_u64().unwrap(),
            tree_hash: tree_hash.to_vec(),
            confirmed_transcript_hash: h(&v["confirmed_transcript_hash"]),
            extensions: vec![],
        }
        .to_bytes()
    }

    /// The private keys each leaf knows (its leaf + the nodes of the path secrets it holds).
    fn private_keys(v: &Value) -> HashMap<u32, (PrivateKeys, Vec<u8>)> {
        let mut m = HashMap::new();
        for l in v["leaves_private"].as_array().unwrap() {
            let leaf = l["index"].as_u64().unwrap() as u32;
            let mut o = PrivateKeys::new();
            o.insert(tree::leaf_to_node(leaf), h(&l["encryption_priv"]));
            for p in l["path_secrets"].as_array().unwrap() {
                let d = p["node"].as_u64().unwrap() as u32;
                o.insert(d, node_key_pair(&h(&p["path_secret"])).0.to_vec());
            }
            m.insert(leaf, (o, h(&l["signature_priv"])));
        }
        m
    }

    #[test]
    fn mls_treekem_vectors() {
        let vectors: Vec<Value> =
            serde_json::from_str(include_str!("../tests/data/mls/treekem.json")).unwrap();
        assert_eq!(vectors.len(), 11);
        let mut decrypted = 0;
        for (vi, v) in vectors.iter().enumerate() {
            let group = h(&v["group_id"]);
            let initial_tree = RatchetTree::from_bytes(&h(&v["ratchet_tree"])).unwrap();
            let private = private_keys(v);
            for (ui, u) in v["update_paths"].as_array().unwrap().iter().enumerate() {
                let at = format!("vector {vi} path {ui}");
                let sender = u["sender"].as_u64().unwrap() as u32;
                let path = UpdatePath::from_bytes(&h(&u["update_path"])).unwrap();
                assert_eq!(path.to_bytes(), h(&u["update_path"]), "{at} round trip");

                let mut rtree = initial_tree.clone();
                let fp = apply_path(&mut rtree, sender, &path, &group, &[])
                    .unwrap_or_else(|e| panic!("{at}: {e}"));
                assert_eq!(
                    rtree.tree_hash().to_vec(),
                    h(&u["tree_hash_after"]),
                    "{at} tree_hash_after"
                );
                let gc = context(v, &rtree.tree_hash());
                for (recipient, expected) in
                    u["path_secrets"].as_array().unwrap().iter().enumerate()
                {
                    let recipient = recipient as u32;
                    if expected.is_null() {
                        continue;
                    }
                    let (keys, _) = &private[&recipient];
                    let s = decrypt_path(&rtree, sender, &fp, &path, recipient, keys, &gc, &[])
                        .unwrap_or_else(|e| panic!("{at} recipient {recipient}: {e}"));
                    assert_eq!(
                        s.nodes[0].1.to_vec(),
                        h(expected),
                        "{at} recipient {recipient}"
                    );
                    assert_eq!(
                        s.commit_secret.to_vec(),
                        h(&u["commit_secret"]),
                        "{at} recipient {recipient} commit secret"
                    );
                    decrypted += 1;
                }
            }
        }
        assert!(decrypted > 50, "only {decrypted} decryptions done");
    }

    #[test]
    fn everyone_decrypts_our_own_path() {
        let vectors: Vec<Value> =
            serde_json::from_str(include_str!("../tests/data/mls/treekem.json")).unwrap();
        for (vi, v) in vectors.iter().enumerate() {
            let group = h(&v["group_id"]);
            let initial_tree = RatchetTree::from_bytes(&h(&v["ratchet_tree"])).unwrap();
            let private = private_keys(v);
            for (&sender, (_, signature)) in &private {
                let mut rtree = initial_tree.clone();
                let template = rtree.leaf(sender).unwrap().clone();
                let generated =
                    generate_path(&mut rtree, sender, template, signature, &group, &[], |o| {
                        context(v, o)
                    })
                    .unwrap_or_else(|e| panic!("vector {vi} sender {sender}: {e}"));

                // Recipient side: apply to the original tree, then decrypt.
                let mut recipient_tree = initial_tree.clone();
                let fp =
                    apply_path(&mut recipient_tree, sender, &generated.path, &group, &[]).unwrap();
                assert_eq!(
                    recipient_tree, rtree,
                    "vector {vi}: both sides have the same tree"
                );
                recipient_tree.verify(&group).unwrap();
                let gc = context(v, &recipient_tree.tree_hash());
                for (&recipient, (keys, _)) in &private {
                    if recipient == sender {
                        continue;
                    }
                    let s = decrypt_path(
                        &recipient_tree,
                        sender,
                        &fp,
                        &generated.path,
                        recipient,
                        keys,
                        &gc,
                        &[],
                    )
                    .unwrap_or_else(|e| panic!("vector {vi} {sender}->{recipient}: {e}"));
                    assert_eq!(s.commit_secret, generated.secrets.commit_secret);
                }
            }
        }
    }
}
