//! Array representation of a left-balanced binary tree (RFC 9420 Appendix C). Node indices: leaves
//! are even (leaf `i` → node `2i`), intermediate nodes are odd. `n` is the number of leaves.

/// The level of a node: the number of trailing 1 bits (leaf 0).
pub fn level(x: u32) -> u32 {
    x.trailing_ones()
}

/// Number of nodes in a tree with `n` leaves.
pub fn node_width(n: u32) -> u32 {
    if n == 0 { 0 } else { 2 * (n - 1) + 1 }
}

/// Root node.
pub fn root(n: u32) -> u32 {
    let w = node_width(n);
    (1u32 << (31 - w.leading_zeros())) - 1
}

pub fn left(x: u32) -> Option<u32> {
    match level(x) {
        0 => None,
        k => Some(x ^ (0x01 << (k - 1))),
    }
}

pub fn right(x: u32) -> Option<u32> {
    match level(x) {
        0 => None,
        k => Some(x ^ (0x03 << (k - 1))),
    }
}

pub fn parent(x: u32, n: u32) -> Option<u32> {
    if x == root(n) {
        return None;
    }
    let k = level(x);
    let b = (x >> (k + 1)) & 1;
    Some((x | (1 << k)) ^ (b << (k + 1)))
}

pub fn sibling(x: u32, n: u32) -> Option<u32> {
    let p = parent(x, n)?;
    if x < p { right(p) } else { left(p) }
}

/// Direct path: from the parent of `x` up to the root (excluding x, including the root).
pub fn direct_path(x: u32, n: u32) -> Vec<u32> {
    let mut path = Vec::new();
    let mut d = x;
    while let Some(p) = parent(d, n) {
        path.push(p);
        d = p;
    }
    path
}

/// Copath: the sibling of each node's child on the direct path (starts with the sibling of x).
pub fn copath(x: u32, n: u32) -> Vec<u32> {
    let mut path = vec![x];
    path.extend(direct_path(x, n));
    path.pop(); // root
    path.into_iter().filter_map(|d| sibling(d, n)).collect()
}

pub fn leaf_to_node(leaf: u32) -> u32 {
    2 * leaf
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn opt(v: &Value) -> Option<u32> {
        v.as_u64().map(|d| d as u32)
    }

    #[test]
    fn mls_tree_math_vectors() {
        let vectors: Vec<Value> =
            serde_json::from_str(include_str!("../tests/data/mls/tree-math.json")).unwrap();
        assert_eq!(vectors.len(), 10);
        for v in vectors {
            let n = v["n_leaves"].as_u64().unwrap() as u32;
            assert_eq!(
                node_width(n),
                v["n_nodes"].as_u64().unwrap() as u32,
                "n={n}"
            );
            assert_eq!(root(n), v["root"].as_u64().unwrap() as u32, "n={n}");
            for x in 0..node_width(n) {
                let i = x as usize;
                assert_eq!(left(x), opt(&v["left"][i]), "left n={n} x={x}");
                assert_eq!(right(x), opt(&v["right"][i]), "right n={n} x={x}");
                assert_eq!(parent(x, n), opt(&v["parent"][i]), "parent n={n} x={x}");
                assert_eq!(sibling(x, n), opt(&v["sibling"][i]), "sibling n={n} x={x}");
            }
        }
    }

    #[test]
    fn paths() {
        // 4 leaves: 0 1 2 3 4 5 6, root 3.
        assert_eq!(direct_path(0, 4), vec![1, 3]);
        assert_eq!(copath(0, 4), vec![2, 5]);
        assert_eq!(direct_path(3, 4), Vec::<u32>::new());
    }
}
