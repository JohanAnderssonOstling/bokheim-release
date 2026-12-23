//! Column layout of a tree of sized nodes.
//!
//! The caller measures each node; roles change colour, not size. The root is
//! centred between two columns of children, and expanded nodes grow outward.
//! Each column slot reserves height for its descendants to avoid overlap.

use gpui::{Bounds, Point, Size, point};

use super::tree::GraphTree;

/// What a node is to the selection, for the caller to draw it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NodeRole {
    Root,
    SelectedRoot,
    Path,
    Selection,
    Fan,
    Context,
}

#[derive(Clone, Copy, Debug)]
pub struct LayoutParams {
    pub column_gap: f32,
    pub row_gap: f32,
}

impl LayoutParams {
    pub fn desktop() -> Self {
        Self { column_gap: 40.0, row_gap: 6.0 }
    }

    pub fn compact() -> Self {
        Self { column_gap: 32.0, row_gap: 12.0 }
    }
}

#[derive(Clone, Debug)]
pub struct PlacedNode {
    pub node: usize,
    pub parent: Option<usize>,
    pub role: NodeRole,
    pub center: Point<f32>,
    /// -1 for left branches, +1 for right branches, zero for the root.
    pub side: f32,
    pub bounds: Bounds<f32>,
}

#[derive(Clone, Debug)]
pub struct GraphEdge {
    pub start: Point<f32>,
    pub end: Point<f32>,
    pub on_path: bool,
}

#[derive(Clone)]
pub struct GraphLayout {
    pub(super) nodes: Vec<PlacedNode>,
    pub(super) edges: Vec<GraphEdge>,
    pub(super) path: Vec<usize>,
    node_index: Vec<Option<usize>>,
}

impl GraphLayout {
    pub fn nodes(&self) -> &[PlacedNode] {
        &self.nodes
    }

    pub fn edges(&self) -> &[GraphEdge] {
        &self.edges
    }

    pub fn path(&self) -> &[usize] {
        &self.path
    }

    pub fn node(&self, node: usize) -> Option<&PlacedNode> {
        self.node_index.get(node).copied().flatten().and_then(|index| self.nodes.get(index))
    }
}

/// Lays out the visible tree using measured sizes in node order.
/// The selection determines emphasis and the open path.
/// `root_sides` assigns each root child to the right (`true`) or left (`false`),
/// in child order. The caller passes one size per node and one side per root
/// child, with a selection inside the tree.
pub fn graph_layout(tree: &GraphTree, selection: usize, root_sides: &[bool], sizes: &[Size<f32>], params: &LayoutParams) -> GraphLayout {
    debug_assert_eq!(sizes.len(), tree.parents.len(), "one size per graph node");
    debug_assert_eq!(root_sides.len(), tree.children(0).len(), "one side per root child");
    let path = tree.ancestry(selection);
    let mut builder = Builder { tree, root_sides, sizes, params, selection, path: &path, nodes: Vec::new(), node_index: vec![None; tree.parents.len()], edges: Vec::new(), column_slots: Vec::new() };
    builder.place(0, if selection == 0 { NodeRole::SelectedRoot } else { NodeRole::Root }, None, point(0.0, 0.0), 0.0);
    builder.reserve_columns();
    builder.columns(0, 0.0, 0.0);
    let Builder { nodes, edges, node_index, .. } = builder;
    GraphLayout { nodes, edges, path, node_index }
}

struct Builder<'a> {
    tree: &'a GraphTree,
    root_sides: &'a [bool],
    sizes: &'a [Size<f32>],
    params: &'a LayoutParams,
    selection: usize,
    path: &'a [usize],
    nodes: Vec<PlacedNode>,
    node_index: Vec<Option<usize>>,
    edges: Vec<GraphEdge>,
    column_slots: Vec<Size<f32>>,
}

impl Builder<'_> {
    fn role(&self, node: usize, parent: usize) -> NodeRole {
        if node == self.selection {
            NodeRole::Selection
        } else if self.path.contains(&node) {
            NodeRole::Path
        } else if parent == self.selection {
            NodeRole::Fan
        } else {
            NodeRole::Context
        }
    }

    fn place(&mut self, node: usize, role: NodeRole, parent: Option<usize>, center: Point<f32>, side: f32) {
        let size = self.sizes[node];
        let bounds = Bounds::new(point(center.x - size.width / 2.0, center.y - size.height / 2.0), size);
        self.node_index[node] = Some(self.nodes.len());
        self.nodes.push(PlacedNode { node, parent, role, center, side, bounds });
    }

    fn placed(&self, node: usize) -> Option<&PlacedNode> {
        self.node_index.get(node).copied().flatten().and_then(|index| self.nodes.get(index))
    }

    /// Reserve a vertical interval for each complete subtree before placing it.
    fn reserve_columns(&mut self) {
        self.column_slots = vec![Size { width: 0.0, height: 0.0 }; self.tree.parents.len()];
        for node in self.tree.traversal().rev() {
            let mut slot = self.sizes[node];
            let children = self.tree.children(node);
            let height = children.clone().map(|child| self.column_slots[child].height).sum::<f32>() + self.params.row_gap * children.len().saturating_sub(1) as f32;
            slot.height = slot.height.max(height);
            self.column_slots[node] = slot;
        }
    }

    /// `side` is zero at the root, then +1 or -1. `outer` is the far edge of
    /// the parent's column.
    fn columns(&mut self, node: usize, side: f32, outer: f32) {
        let tree = self.tree;
        let children = tree.children(node);
        if children.len() == 0 {
            return;
        }
        let Some(parent) = self.placed(node) else { return };
        let (parent_center, parent_width) = (parent.center, parent.bounds.size.width);

        let root_sides = self.root_sides;
        let first_child = children.start;
        let directions = if side == 0.0 { [1.0, -1.0] } else { [side, 0.0] };
        for direction in directions {
            if direction == 0.0 {
                continue;
            }
            // Filtering preserves the original sibling order on each side.
            let group = children.clone().filter(|child| side != 0.0 || root_sides[*child - first_child] == (direction > 0.0));
            let count = group.clone().count();
            if count == 0 {
                continue;
            }
            let column_height: f32 = group.clone().map(|kid| self.column_slots[kid].height).sum::<f32>() + self.params.row_gap * (count - 1) as f32;
            let parent_outer = if side == 0.0 { parent_center.x + direction * parent_width / 2.0 } else { outer };
            let edge = parent_outer + direction * self.params.column_gap;
            let column_outer = edge + direction * group.clone().map(|kid| self.column_slots[kid].width).fold(0.0, f32::max);
            let mut y = parent_center.y - column_height / 2.0;
            for kid in group.clone() {
                let slot = self.column_slots[kid];
                let role = self.role(kid, node);
                let width = self.sizes[kid].width;
                let center = point(edge + direction * slot.width / 2.0, y + slot.height / 2.0);
                self.edges.push(GraphEdge {
                    start: point(parent_center.x + direction * parent_width / 2.0, parent_center.y),
                    end: point(center.x - direction * width / 2.0, center.y),
                    on_path: self.path.contains(&node) && self.path.contains(&kid),
                });
                self.place(kid, role, Some(node), center, direction);
                y += slot.height + self.params.row_gap;
            }
            for kid in group {
                self.columns(kid, direction, column_outer);
            }
        }
    }
}
