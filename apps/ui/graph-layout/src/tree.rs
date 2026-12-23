//! The tree a graph draws.

use std::ops::Range;

/// Breadth-first nodes: node zero is the root, and every other node names an
/// earlier parent. Each parent's children form one consecutive group.
pub struct GraphTree {
    pub(super) parents: Vec<Option<usize>>,
    first_child: Vec<usize>,
}

impl GraphTree {
    /// `parents` must be breadth-first with the only root at index zero; the
    /// caller builds it that way, so anything else is a bug.
    pub fn new(parents: Vec<Option<usize>>) -> Self {
        debug_assert_eq!(parents.first(), Some(&None), "graph root must be node zero");
        let mut first_child = vec![0; parents.len()];
        let mut previous = 0;
        for (node, parent) in parents.iter().enumerate().skip(1) {
            let parent = parent.expect("every non-root graph node has a parent");
            debug_assert!(parent < node && parent >= previous, "graph parents follow breadth-first order");
            first_child[parent] += 1;
            previous = parent;
        }
        let mut next = 1;
        for offset in &mut first_child {
            let count = *offset;
            *offset = next;
            next += count;
        }
        Self { parents, first_child }
    }

    pub(super) fn children(&self, node: usize) -> Range<usize> {
        self.first_child[node]..self.first_child.get(node + 1).copied().unwrap_or(self.parents.len())
    }

    pub(super) fn traversal(&self) -> Range<usize> {
        0..self.parents.len()
    }

    /// The path from the root to node `id`, both included.
    pub fn ancestry(&self, id: usize) -> Vec<usize> {
        let mut path: Vec<usize> = std::iter::successors(Some(id), |&node| self.parents[node]).collect();
        path.reverse();
        path
    }
}

#[cfg(test)]
mod tests {
    use super::GraphTree;

    #[test]
    fn breadth_first_nodes_have_a_bounded_path_to_the_root() {
        let tree = GraphTree::new(vec![None, Some(0), Some(0), Some(1)]);
        assert_eq!(tree.ancestry(3), vec![0, 1, 3]);
    }
}
