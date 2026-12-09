//! Ratchet tree (RFC 9420 §7): nodes, the format of the `ratchet_tree` extension, resolution
//! (§4.1.1), tree hash (§7.8) and parent hash verification (§7.9).
//!
//! The tree is always **full**: the number of leaves is a power of 2, the number of nodes `2n - 1`.
//! Trailing blank nodes are dropped when writing and filled with blanks when reading (§12.4.3.3).

use crate::crypto::{self, NH};
use crate::mls::{LeafNode, LeafNodeSource, unsupported};
use crate::protection::{self, ProtectionError};
use crate::tls::{Reader, Tls, TlsResult, Writer};
use crate::tree;

/// §7.1 ParentNode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentNode {
    pub encryption_key: Vec<u8>,
    pub parent_hash: Vec<u8>,
    /// The **leaf** indices of the unmerged leaves.
    pub unmerged_leaves: Vec<u32>,
}

impl Tls for ParentNode {
    fn encode(&self, w: &mut Writer) {
        w.opaque(&self.encryption_key);
        w.opaque(&self.parent_hash);
        self.unmerged_leaves.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(ParentNode {
            encryption_key: r.opaque()?.to_vec(),
            parent_hash: r.opaque()?.to_vec(),
            unmerged_leaves: Tls::decode(r)?,
        })
    }
}

/// §7.1 Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Leaf(LeafNode),
    Parent(ParentNode),
}

impl Tls for Node {
    fn encode(&self, w: &mut Writer) {
        match self {
            Node::Leaf(l) => {
                w.u8(1);
                l.encode(w);
            }
            Node::Parent(p) => {
                w.u8(2);
                p.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u8()? {
            1 => Ok(Node::Leaf(LeafNode::decode(r)?)),
            2 => Ok(Node::Parent(ParentNode::decode(r)?)),
            t => unsupported("NodeType", t),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatchetTree {
    /// All nodes of the full tree; `None` is a blank node.
    pub nodes: Vec<Option<Node>>,
}

impl Tls for RatchetTree {
    fn encode(&self, w: &mut Writer) {
        let end = self
            .nodes
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |i| i + 1);
        w.sub(|inner| self.nodes[..end].iter().for_each(|d| d.encode(inner)));
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        let mut nodes: Vec<Option<Node>> = Tls::decode(r)?;
        let leaves = (nodes.len() as u32).div_ceil(2).max(1).next_power_of_two();
        nodes.resize(tree::node_width(leaves) as usize, None);
        Ok(RatchetTree { nodes })
    }
}

impl RatchetTree {
    pub fn leaf_count(&self) -> u32 {
        (self.nodes.len() as u32).div_ceil(2)
    }

    pub fn node(&self, x: u32) -> Option<&Node> {
        self.nodes.get(x as usize).and_then(Option::as_ref)
    }

    pub fn leaf(&self, leaf: u32) -> Option<&LeafNode> {
        match self.node(tree::leaf_to_node(leaf)) {
            Some(Node::Leaf(l)) => Some(l),
            _ => None,
        }
    }

    /// §12.1.1 / §7.7: puts the leaf in the leftmost blank leaf; if there is none, extends the
    /// tree to the right to twice its size. It is added to the unmerged list of the non-blank
    /// parent nodes on its path. Returns the leaf index.
    pub fn add_leaf(&mut self, leaf: LeafNode) -> u32 {
        let index = match (0..self.leaf_count()).find(|&l| self.leaf(l).is_none()) {
            Some(l) => l,
            None => {
                let old = self.leaf_count();
                self.nodes.resize(tree::node_width(old * 2) as usize, None);
                old
            }
        };
        let d = tree::leaf_to_node(index);
        self.nodes[d as usize] = Some(Node::Leaf(leaf));
        for p in tree::direct_path(d, self.leaf_count()) {
            if let Some(Node::Parent(u)) = &mut self.nodes[p as usize] {
                u.unmerged_leaves.push(index);
            }
        }
        index
    }

    /// §12.1.3 / §7.7: blanks the leaf and the intermediate nodes on its path to the root, then
    /// truncates the tree by half as long as the right half is completely blank.
    pub fn remove_leaf(&mut self, leaf: u32) {
        let d = tree::leaf_to_node(leaf);
        if let Some(slot) = self.nodes.get_mut(d as usize) {
            *slot = None;
        }
        for p in tree::direct_path(d, self.leaf_count()) {
            self.nodes[p as usize] = None;
        }
        while self.leaf_count() > 1 {
            let half = self.leaf_count() / 2;
            let right_blank = self.nodes[tree::node_width(half) as usize..]
                .iter()
                .all(Option::is_none);
            if !right_blank {
                break;
            }
            self.nodes.truncate(tree::node_width(half) as usize);
        }
    }

    /// §4.1.1 resolution (node indices).
    pub fn resolution(&self, x: u32) -> Vec<u32> {
        match self.node(x) {
            Some(Node::Leaf(_)) => vec![x],
            Some(Node::Parent(p)) => {
                let mut r = vec![x];
                r.extend(p.unmerged_leaves.iter().map(|&l| tree::leaf_to_node(l)));
                r
            }
            None => match (tree::left(x), tree::right(x)) {
                (Some(l), Some(r)) => {
                    let mut v = self.resolution(l);
                    v.extend(self.resolution(r));
                    v
                }
                _ => vec![],
            },
        }
    }

    /// The tree hash of the root (GroupContext.tree_hash).
    pub fn tree_hash(&self) -> [u8; NH] {
        self.node_tree_hash(tree::root(self.leaf_count()), &[])
    }

    /// §7.8 tree hash of a node. The `excluded` leaves count as blank and are removed from the
    /// unmerged lists of parent nodes ("original sibling tree hash", §7.9).
    pub fn node_tree_hash(&self, x: u32, excluded: &[u32]) -> [u8; NH] {
        let mut w = Writer::default();
        if tree::level(x) == 0 {
            let index = x / 2;
            w.u8(1);
            w.u32(index);
            match self.node(x) {
                Some(Node::Leaf(l)) if !excluded.contains(&index) => {
                    w.u8(1);
                    l.encode(&mut w);
                }
                _ => w.u8(0),
            }
        } else {
            w.u8(2);
            match self.node(x) {
                Some(Node::Parent(p)) => {
                    let mut p = p.clone();
                    p.unmerged_leaves.retain(|l| !excluded.contains(l));
                    w.u8(1);
                    p.encode(&mut w);
                }
                _ => w.u8(0),
            }
            let left = tree::left(x).expect("a parent node has a left child");
            let right = tree::right(x).expect("a parent node has a right child");
            w.opaque(&self.node_tree_hash(left, excluded));
            w.opaque(&self.node_tree_hash(right, excluded));
        }
        crypto::hash(&w.data)
    }

    /// §7.9 ParentHash(P, original_sibling_tree_hash).
    pub fn parent_hash(p: &ParentNode, sibling_hash: &[u8]) -> [u8; NH] {
        let mut w = Writer::default();
        w.opaque(&p.encryption_key);
        w.opaque(&p.parent_hash);
        w.opaque(sibling_hash);
        crypto::hash(&w.data)
    }

    /// The stored parent hash of a node (a leaf has one only with a `commit` source).
    fn stored_parent_hash(&self, d: u32) -> Option<&[u8]> {
        match self.node(d)? {
            Node::Parent(p) => Some(&p.parent_hash),
            Node::Leaf(l) => match &l.source {
                LeafNodeSource::Commit { parent_hash } => Some(parent_hash),
                _ => None,
            },
        }
    }

    /// §7.9.2: is parent node `x` chained through **exactly one** descendant (D) whose parent
    /// hash is valid with respect to it ("top down" verification)?
    pub fn parent_hash_valid(&self, x: u32) -> bool {
        let Some(Node::Parent(p)) = self.node(x) else {
            return true;
        };
        let (Some(left), Some(right)) = (tree::left(x), tree::right(x)) else {
            return false;
        };
        let valid_descendants =
            [(left, right), (right, left)]
                .into_iter()
                .map(|(child, sibling)| {
                    let expected =
                        Self::parent_hash(p, &self.node_tree_hash(sibling, &p.unmerged_leaves));
                    let res = self.resolution(child);
                    res.iter()
                        .filter(|&&d| {
                            if self.stored_parent_hash(d) != Some(&expected[..]) {
                                return false;
                            }
                            // P's unmerged leaves in C's subtree = resolution(C) - {d}.
                            let (start, end) = subtree_range(child);
                            let mut below: Vec<u32> = p
                                .unmerged_leaves
                                .iter()
                                .map(|&l| tree::leaf_to_node(l))
                                .filter(|n| (start..=end).contains(n))
                                .collect();
                            let mut rest: Vec<u32> =
                                res.iter().copied().filter(|&n| n != d).collect();
                            below.sort_unstable();
                            rest.sort_unstable();
                            below == rest
                        })
                        .count()
                });
        valid_descendants.sum::<usize>() == 1
    }

    /// Are the parent hashes of all parent nodes valid and all leaf signatures correct?
    pub fn verify(&self, group_id: &[u8]) -> Result<(), TreeError> {
        for x in (1..self.nodes.len() as u32).step_by(2) {
            if !self.parent_hash_valid(x) {
                return Err(TreeError::InvalidParentHash(x));
            }
        }
        for l in 0..self.leaf_count() {
            if let Some(leaf) = self.leaf(l) {
                protection::verify_leaf(leaf, Some((group_id, l)))
                    .map_err(|e| TreeError::LeafSignature(l, e))?;
            }
        }
        Ok(())
    }
}

/// The range of node indices covered by a node's subtree.
fn subtree_range(x: u32) -> (u32, u32) {
    let k = tree::level(x);
    let half = (1u32 << k) - 1;
    (x - half, x + half)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeError {
    InvalidParentHash(u32),
    LeafSignature(u32, ProtectionError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn h(v: &Value) -> Vec<u8> {
        let s = v.as_str().unwrap();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn mls_tree_validation_vectors() {
        let vectors: Vec<Value> =
            serde_json::from_str(include_str!("../tests/data/mls/tree-validation.json")).unwrap();
        assert_eq!(vectors.len(), 14);
        for (i, v) in vectors.iter().enumerate() {
            let raw = h(&v["tree"]);
            let tree = RatchetTree::from_bytes(&raw).unwrap_or_else(|e| panic!("tree {i}: {e}"));
            assert_eq!(tree.to_bytes(), raw, "tree {i} round trip");

            let hashes = v["tree_hashes"].as_array().unwrap();
            let resolutions = v["resolutions"].as_array().unwrap();
            assert_eq!(hashes.len(), tree.nodes.len(), "tree {i} node count");
            for x in 0..tree.nodes.len() as u32 {
                assert_eq!(
                    tree.node_tree_hash(x, &[]).to_vec(),
                    h(&hashes[x as usize]),
                    "tree {i} node {x} tree hash"
                );
                let expected: Vec<u32> = resolutions[x as usize]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|n| n.as_u64().unwrap() as u32)
                    .collect();
                assert_eq!(tree.resolution(x), expected, "tree {i} node {x} resolution");
            }
            tree.verify(&h(&v["group_id"]))
                .unwrap_or_else(|e| panic!("tree {i} must be valid: {e:?}"));
        }
    }

    #[test]
    fn add_remove_leaf_and_truncation() {
        use crate::mls::{Capabilities, Credential};
        let leaf = |i: u8| LeafNode {
            encryption_key: vec![i],
            signature_key: vec![i],
            credential: Credential { identity: vec![i] },
            capabilities: Capabilities::default(),
            source: LeafNodeSource::Update,
            extensions: vec![],
            signature: vec![],
        };
        let mut a = RatchetTree { nodes: vec![None] };
        assert_eq!(a.add_leaf(leaf(0)), 0);
        assert_eq!(a.add_leaf(leaf(1)), 1);
        assert_eq!(a.add_leaf(leaf(2)), 2);
        assert_eq!(a.leaf_count(), 4);
        a.remove_leaf(1);
        assert_eq!(a.leaf_count(), 4, "leaf 2 is still on the right");
        assert_eq!(a.add_leaf(leaf(9)), 1, "the leftmost blank is filled");
        a.remove_leaf(2);
        assert_eq!(a.leaf_count(), 2, "truncated once the right half is blank");
        a.remove_leaf(1);
        assert_eq!(a.leaf_count(), 1);
        assert!(a.leaf(0).is_some());
    }

    #[test]
    fn corrupt_parent_hash_is_caught() {
        let vectors: Vec<Value> =
            serde_json::from_str(include_str!("../tests/data/mls/tree-validation.json")).unwrap();
        // Corrupt a parent hash in the first tree that has a parent node.
        for v in &vectors {
            let mut tree = RatchetTree::from_bytes(&h(&v["tree"])).unwrap();
            let Some(x) = (1..tree.nodes.len()).step_by(2).find(
                |&x| matches!(&tree.nodes[x], Some(Node::Parent(p)) if !p.parent_hash.is_empty()),
            ) else {
                continue;
            };
            if let Some(Node::Parent(p)) = &mut tree.nodes[x] {
                p.encryption_key[5] ^= 1;
            }
            assert!(tree.verify(&h(&v["group_id"])).is_err());
            return;
        }
        panic!("no tree with a parent node found");
    }
}
