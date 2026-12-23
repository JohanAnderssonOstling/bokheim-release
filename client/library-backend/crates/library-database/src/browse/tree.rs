//! One read schema and tree implementation for folders and subject routes.
use super::books::BookQuery;
use super::{BrowseOptions, invalid_integer_column, ordering, parse_uuid_column};
use crate::query_methods::text_column;
use crate::{DatabaseError, SqlParam};
use library_model::{BrowseHierarchy, BrowseHierarchyNode, BrowseLocation, BrowsePathSegment, BrowseRow, DirId, ROOT_DIR_ID};
use rusqlite::{
    Row,
    types::{Value, ValueRef},
};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Folders,
    Subjects,
    Catalog,
}

impl Source {
    /// The tree a location belongs to, and its node id as SQL binds it.
    fn of(location: BrowseLocation) -> Result<(Self, Value), DatabaseError> {
        match location {
            BrowseLocation::Folder(id) => Ok((Self::Folders, Value::Text(id.to_string()))),
            BrowseLocation::Subject(id) => Ok((Self::Subjects, Value::Integer(id))),
            BrowseLocation::Catalog(id) => Ok((Self::Catalog, Value::Integer(id))),
            _ => Err(DatabaseError::from("browse location has no tree")),
        }
    }

    fn root_id(self) -> Value {
        match self {
            Self::Folders => Value::Text(ROOT_DIR_ID.to_string()),
            Self::Subjects | Self::Catalog => Value::Integer(0),
        }
    }

    fn location(self, row: &Row<'_>, column: usize) -> rusqlite::Result<BrowseLocation> {
        Ok(match self {
            Self::Folders => BrowseLocation::Folder(parse_uuid_column(text_column(row, column)?, column)?),
            Self::Subjects => BrowseLocation::Subject(row.get(column)?),
            Self::Catalog => BrowseLocation::Catalog(row.get(column)?),
        })
    }

    fn relations(self, recursive: bool) -> String {
        let source = match self {
            Self::Folders => "nodes(id,parent_id,name) AS NOT MATERIALIZED (
                SELECT id,parent_id,CASE WHEN id=:global_root THEN 'Folders' ELSE name END FROM dir WHERE deleted_at IS NULL
            ), memberships(node_id,book_id,directory_id) AS NOT MATERIALIZED (
                SELECT p.dir_id,p.book_row_id,p.dir_id FROM book_dir p JOIN dir d ON d.id=p.dir_id AND d.deleted_at IS NULL WHERE p.deleted_at IS NULL
            )"
            .to_owned(),
            Self::Subjects | Self::Catalog => String::from(
                "nodes(id,parent_id,name) AS NOT MATERIALIZED (
                SELECT r.route_id,r.parent_route_id,(SELECT c.preferred_label FROM curated.concept c WHERE c.concept_id=r.concept_id) FROM curated.unified_concept_route r
            ), memberships(node_id,book_id,directory_id) AS NOT MATERIALIZED (
                SELECT r.route_id,a.book_row_id,NULL FROM book_unified_concept a JOIN curated.unified_concept_route r ON r.concept_id=a.concept_id
            )",
            ),
        };
        let descendants = if recursive { "UNION SELECT n.id FROM scope s CROSS JOIN nodes n ON n.parent_id=s.id WHERE :folders OR n.id IN (SELECT id FROM available)" } else { "" };
        format!(
            ", {source}, available(id) AS (
            SELECT node_id FROM memberships UNION SELECT n.parent_id FROM available a JOIN nodes n ON n.id=a.id WHERE n.parent_id IS NOT NULL
        ), scope(id) AS (SELECT :root WHERE NOT :folders OR EXISTS(SELECT 1 FROM nodes WHERE id=:root) {descendants})"
        )
    }
}

/// Subject branches with at most this many books fold into their parent.
const FOLDED_BOOKS: usize = 2;

struct Node {
    parent: Option<BrowseLocation>,
    row: BrowseRow,
    preferred: bool,
}

pub(super) struct Tree {
    root: BrowseLocation,
    source: Source,
    pub(super) path: Vec<BrowsePathSegment>,
    nodes: HashMap<BrowseLocation, Node>,
    children: HashMap<BrowseLocation, Vec<BrowseLocation>>,
    /// Subject nodes compacted into the root, whose books list loose there.
    pub(super) absorbed: Vec<i64>,
}

impl Tree {
    /// Bottom-up: small branches fold into their parent, and a node
    /// takes over the children of its only child. Counts
    /// are unchanged since every shown node already counted its whole subtree.
    fn compact(&mut self) {
        let mut order = vec![self.root];
        let mut cursor = 0;
        while cursor < order.len() {
            let node = order[cursor];
            order.extend(self.children.get(&node).into_iter().flatten().copied());
            cursor += 1;
        }
        let mut absorbed = HashMap::<BrowseLocation, Vec<BrowseLocation>>::new();
        let mut absorb = |into: BrowseLocation, child: BrowseLocation| {
            let mut moved = absorbed.remove(&child).unwrap_or_default();
            moved.push(child);
            absorbed.entry(into).or_default().append(&mut moved);
        };
        for &node in order.iter().rev() {
            let mut kept = Vec::new();
            for child in self.children.remove(&node).unwrap_or_default() {
                if self.nodes[&child].row.book_count <= FOLDED_BOOKS {
                    absorb(node, child);
                } else {
                    kept.push(child);
                }
            }
            if let [child] = kept[..] {
                kept = self.children.remove(&child).unwrap_or_default();
                for grandchild in &kept {
                    if let Some(entry) = self.nodes.get_mut(grandchild) {
                        entry.parent = Some(node);
                    }
                }
                absorb(node, child);
            }
            if !kept.is_empty() {
                self.children.insert(node, kept);
            }
        }
        self.absorbed = absorbed
            .remove(&self.root)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|node| match node {
                BrowseLocation::Subject(id) | BrowseLocation::Catalog(id) => Some(id),
                _ => None,
            })
            .collect();
    }

    pub(super) fn children(&self, parent: BrowseLocation, options: &BrowseOptions) -> Vec<BrowseRow> {
        let mut scope = self.children.get(&parent).cloned().unwrap_or_default();
        if !options.search.is_empty() {
            let mut cursor = 0;
            while cursor < scope.len() {
                if let Some(children) = self.children.get(&scope[cursor]) {
                    scope.extend_from_slice(children);
                }
                cursor += 1;
            }
        }
        let mut rows = Vec::new();
        for id in scope {
            let node = &self.nodes[&id];
            if !options.search.is_empty() && !book_model::normalize_search_text(&node.row.name).contains(&options.search) {
                continue;
            }
            let mut row = node.row.clone();
            if !options.search.is_empty() {
                let mut path = Vec::new();
                let mut ancestor = node.parent;
                while let Some(current) = ancestor.filter(|&current| current != self.root) {
                    let Some(node) = self.nodes.get(&current) else { break };
                    path.push(node.row.name.as_str());
                    ancestor = node.parent;
                }
                path.reverse();
                if self.source == Source::Folders {
                    path.splice(0..0, self.path.iter().map(|part| part.name.as_str()));
                }
                row.path = (!path.is_empty()).then(|| path.join(" \u{203a} "));
            }
            rows.push(row);
        }
        rows.sort_by_key(|row| row.id);
        ordering::sort_rows(&mut rows, options.chip_sort);
        if self.source == Source::Catalog {
            ordering::prefer_rows(&mut rows, &|row| self.nodes[&row.id].preferred);
        }
        rows
    }

    /// A breadth-first walk, so each parent's children are packed together.
    pub(super) fn hierarchy(&self, options: &BrowseOptions) -> BrowseHierarchy {
        let mut root = self.nodes[&self.root].row.clone();
        root.size_bytes = None;
        let mut nodes = vec![BrowseHierarchyNode { row: root, parent: None, first_child: 1 }];
        let mut cursor = 0;
        while cursor < nodes.len() {
            nodes[cursor].first_child = nodes.len();
            for row in self.children(nodes[cursor].row.id, options) {
                nodes.push(BrowseHierarchyNode { row, parent: Some(cursor), first_child: 0 });
            }
            cursor += 1;
        }
        BrowseHierarchy { nodes }
    }
}

impl BookQuery<'_> {
    fn read_tree(&self, root: BrowseLocation, recursive: bool, sql: &str, parameters: &[(&str, &SqlParam<'_>)], read: impl FnMut(&Row<'_>) -> rusqlite::Result<()>) -> Result<(), DatabaseError> {
        let (source, root) = Source::of(root)?;
        if source == Source::Catalog {
            crate::attach_taxonomy(self.connection)?;
        }
        let global_root = source.root_id();
        let folders = source == Source::Folders;
        let show_empty = folders && self.options.file_types == 0 && self.options.languages.is_empty() && !self.options.hide_finished && !self.options.downloaded_only;
        let mut arguments: Vec<(&str, &SqlParam<'_>)> = vec![(":root", &root), (":global_root", &global_root), (":folders", &folders), (":show_empty", &show_empty)];
        arguments.extend_from_slice(parameters);
        self.read(&format!("{} {sql}", source.relations(recursive)), &arguments, read)
    }

    pub(super) fn tree(&self, root: BrowseLocation) -> Result<Tree, DatabaseError> {
        let (source, _) = Source::of(root)?;
        let mut nodes = HashMap::new();
        self.read_tree(
            root,
            true,
            ", member_nodes(book,node,downloaded,size,preferred) AS (
                SELECT e.row_id,m.node_id,e.downloaded,e.size_bytes,e.source_priority=0
                FROM scope s CROSS JOIN memberships m ON m.node_id=s.id CROSS JOIN eligible e ON e.row_id=m.book_id
                UNION SELECT w.book,n.parent_id,w.downloaded,w.size,w.preferred FROM member_nodes w
                JOIN nodes n ON n.id=w.node WHERE w.node!=:root AND n.parent_id IS NOT NULL
            ), totals AS (
                SELECT node,count(*) AS books,sum(downloaded) AS downloaded,
                    COALESCE(sum(CASE WHEN size>0 THEN size ELSE 0 END),0) AS bytes,
                    count(CASE WHEN size>0 THEN book END) AS sized,max(preferred) AS preferred
                FROM member_nodes GROUP BY node
            )
            SELECT COALESCE(n.id,s.id),n.parent_id,COALESCE(n.name,'Subject'),COALESCE(t.books,0),COALESCE(t.downloaded,0),COALESCE(t.bytes,0),COALESCE(t.sized,0),COALESCE(t.preferred,0)
            FROM scope s LEFT JOIN nodes n ON n.id=s.id LEFT JOIN totals t ON t.node=s.id
            WHERE :show_empty OR s.id=:root OR t.books>0",
            &[],
            |row| {
                let location = source.location(row, 0)?;
                let parent = if matches!(row.get_ref(1)?, ValueRef::Null) { None } else { Some(source.location(row, 1)?) };
                let total = count(row, 3)?;
                let size = u64::try_from(row.get::<_, i64>(5)?).map_err(|_| invalid_integer_column(5, "tree size must not be negative"))?;
                nodes.insert(
                    location,
                    Node {
                        parent,
                        row: BrowseRow {
                            page_turn: None,
                            id: location,
                            name: row.get(2)?,
                            path: None,
                            book_count: total,
                            downloaded_book_count: count(row, 4)?,
                            size_bytes: (source == Source::Folders && count(row, 6)? == total).then_some(size),
                        },
                        preferred: row.get(7)?,
                    },
                );
                Ok(())
            },
        )?;
        nodes.entry(root).or_insert_with(|| Node {
            parent: None,
            row: BrowseRow { page_turn: None, id: root, name: if source == Source::Folders { "Folders" } else { "Subject" }.into(), path: None, book_count: 0, downloaded_book_count: 0, size_bytes: None },
            preferred: false,
        });
        let mut children = HashMap::<_, Vec<_>>::new();
        for (&location, node) in &nodes {
            if location != root
                && let Some(parent) = node.parent
            {
                children.entry(parent).or_default().push(location);
            }
        }
        let path = self.tree_paths(root, "SELECT :root", &[])?.pop().unwrap_or_default();
        let mut tree = Tree { root, source, path, nodes, children, absorbed: Vec::new() };
        if source != Source::Folders {
            tree.compact();
        }
        Ok(tree)
    }

    /// Books in the scope, plus those of subject nodes `absorbed` into it.
    pub(super) fn tree_books(&self, root: BrowseLocation, recursive: bool, absorbed: &[i64]) -> Result<Vec<(i64, Option<DirId>)>, DatabaseError> {
        let sql = format!(
            "SELECT DISTINCT e.row_id,m.directory_id FROM (SELECT id FROM scope UNION SELECT value FROM json_each(:absorbed)) s
            CROSS JOIN memberships m ON m.node_id=s.id
            CROSS JOIN eligible e ON e.row_id=m.book_id WHERE :search='' OR text_match=1 ORDER BY {},m.directory_id",
            self.order()
        );
        let absorbed = serde_json::to_string(absorbed)?;
        let mut books = Vec::new();
        self.read_tree(root, recursive, &sql, &[(":absorbed", &absorbed)], |row| {
            let directory = row.get::<_, Option<String>>(1)?.map(|value| parse_uuid_column(&value, 1)).transpose()?;
            books.push((row.get(0)?, directory));
            Ok(())
        })?;
        Ok(books)
    }

    /// One root-first path per distinct node `leaves` selects.
    fn tree_paths(&self, root: BrowseLocation, leaves: &str, parameters: &[(&str, &SqlParam<'_>)]) -> Result<Vec<Vec<BrowsePathSegment>>, DatabaseError> {
        let (source, _) = Source::of(root)?;
        let mut paths = BTreeMap::<BrowseLocation, Vec<BrowsePathSegment>>::new();
        self.read_tree(
            root,
            false,
            &format!(
                ", leaves(id) AS ({leaves}), ancestry(leaf,id,depth) AS (
                SELECT id,id,0 FROM leaves
                UNION ALL SELECT a.leaf,n.parent_id,a.depth+1 FROM ancestry a JOIN nodes n ON n.id=a.id WHERE a.id!=:global_root AND n.parent_id IS NOT NULL
            ) SELECT a.leaf,n.id,n.name FROM ancestry a JOIN nodes n ON n.id=a.id
            WHERE n.id!=:global_root ORDER BY a.leaf,a.depth DESC"
            ),
            parameters,
            |row| {
                paths.entry(source.location(row, 0)?).or_default().push(BrowsePathSegment { id: source.location(row, 1)?, name: row.get(2)? });
                Ok(())
            },
        )?;
        Ok(paths.into_values().collect())
    }

    pub(super) fn book_tree_paths(&self, root: BrowseLocation, book: i64) -> Result<Vec<Vec<BrowsePathSegment>>, DatabaseError> {
        self.tree_paths(root, "SELECT DISTINCT node_id FROM memberships WHERE book_id=:book", &[(":book", &book)])
    }
}

fn count(row: &Row<'_>, column: usize) -> rusqlite::Result<usize> {
    usize::try_from(row.get::<_, i64>(column)?).map_err(|_| invalid_integer_column(column, "tree count must fit in usize"))
}

#[cfg(test)]
mod tests;
