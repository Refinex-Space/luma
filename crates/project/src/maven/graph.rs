use super::{
    MavenDependency, MavenModule,
    model::{dependency_coordinate, identifier, version},
};
use anyhow::{Context as _, Result, ensure};
use std::{collections::HashMap, hash::Hash, ops::Range};

const MAX_REPORT_BYTES: usize = 32 * 1024 * 1024;
const MAX_NODES: usize = 250_000;
const MAX_DEPTH: usize = 64;

/// Identifies a particular occurrence within one graph snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MavenNodeId(usize);

impl MavenNodeId {
    pub fn index(self) -> usize {
        self.0
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum MavenResolution {
    Selected,
    /// The version Maven named, even if the selected report cannot corroborate it.
    Conflict(String),
    Duplicate,
    Cycle,
    Omitted,
    #[default]
    Unknown,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MavenNode {
    pub module: usize,
    pub depth: usize,
    pub parent: Option<MavenNodeId>,
    pub children: Vec<MavenNodeId>,
    pub coordinate: String,
    pub scope: String,
    /// Verbose text can omit this flag even for an optional dependency.
    pub optional: Option<bool>,
    pub resolution: MavenResolution,
    pub winner: Option<MavenNodeId>,
    pub version_managed_from: Option<String>,
    pub scope_managed_from: Option<String>,
    pub scope_updated_from: Option<String>,
    pub scope_not_updated_to: Option<String>,
    /// Only direct edges can refer to the importing module's dependencies.
    pub declaration: Option<usize>,
    pub managed: Option<usize>,
    artifact: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ModuleTree {
    range: Range<usize>,
    complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MavenDependencyGraph {
    nodes: Vec<MavenNode>,
    modules: Vec<ModuleTree>,
    occurrences: Vec<Vec<MavenNodeId>>,
}

/// A dependency management key for the compact coordinates in the effective model.
pub fn key(coordinate: &str) -> Option<String> {
    let (prefix, revision) = coordinate.rsplit_once(':')?;
    version(revision).ok()?;
    let mut parts = prefix.split(':');
    identifier(parts.next()?).ok()?;
    identifier(parts.next()?).ok()?;
    let Some(kind) = parts.next() else {
        return Some(format!("{prefix}:jar"));
    };
    identifier(kind).ok()?;
    if let Some(classifier) = parts.next() {
        identifier(classifier).ok()?;
    }
    parts.next().is_none().then(|| prefix.to_owned())
}

impl MavenDependencyGraph {
    pub fn parse(modules: &[MavenModule], verbose: &str) -> Result<Self> {
        ensure!(
            verbose.len() <= MAX_REPORT_BYTES && modules.len() <= MAX_NODES,
            "Maven verbose tree exceeds the size limit"
        );
        let mut roots = HashMap::new();
        for (index, module) in modules.iter().enumerate() {
            let coordinate = format!(
                "{}:{}:{}:{}",
                module.group_id, module.artifact_id, module.packaging, module.version
            );
            ensure!(
                roots.insert(coordinate, index).is_none(),
                "Duplicate Maven module"
            );
        }

        let mut graph = Self {
            nodes: Vec::new(),
            modules: vec![ModuleTree::default(); modules.len()],
            occurrences: Vec::new(),
        };
        let mut artifacts = HashMap::new();
        let mut path = Vec::<MavenNodeId>::new();
        for line in verbose
            .trim_start_matches('\u{feff}')
            .lines()
            .filter(|line| !line.is_empty())
        {
            ensure!(
                graph.nodes.len() < MAX_NODES && line.len() <= 8192,
                "Maven verbose tree exceeds the size limit"
            );
            let id = MavenNodeId(graph.nodes.len());
            let (depth, text) = indentation(line)?;
            ensure!(depth <= path.len(), "Missing Maven dependency parent");
            path.truncate(depth);
            let (mut node, artifact) = if let Some(&parent) = path.last() {
                let ancestor = graph
                    .nodes
                    .get_mut(parent.0)
                    .context("Invalid Maven parent")?;
                ancestor.children.push(id);
                let tree = graph
                    .modules
                    .get_mut(ancestor.module)
                    .context("Missing Maven module")?;
                let mut node = MavenNode {
                    module: ancestor.module,
                    parent: Some(parent),
                    depth,
                    ..Default::default()
                };
                tree.complete &= node.parse_dependency(text)?;
                tree.range.end = id.0 + 1;
                let artifact = key(&node.coordinate).context("Invalid Maven artifact")?;
                (node, artifact)
            } else {
                let index = roots
                    .remove(text)
                    .context("Unexpected Maven verbose tree")?;
                let module = modules.get(index).context("Missing Maven module")?;
                let tree = graph
                    .modules
                    .get_mut(index)
                    .context("Missing Maven module")?;
                tree.range = id.0..id.0 + 1;
                tree.complete = true;
                let node = MavenNode {
                    module: index,
                    coordinate: module.coordinate(),
                    resolution: MavenResolution::Selected,
                    ..Default::default()
                };
                (node, key(text).context("Invalid Maven module")?)
            };
            node.artifact = *artifacts.entry(artifact).or_insert_with(|| {
                graph.occurrences.push(Vec::new());
                graph.occurrences.len() - 1
            });
            graph
                .occurrences
                .get_mut(node.artifact)
                .context("Missing Maven artifact")?
                .push(id);
            graph.nodes.push(node);
            path.push(id);
        }
        ensure!(roots.is_empty(), "Missing Maven verbose tree");
        for (tree, module) in graph.modules.iter_mut().zip(modules) {
            let nodes = graph
                .nodes
                .get_mut(tree.range.clone())
                .context("Invalid Maven tree")?;
            tree.complete &= reconcile(nodes, tree.range.start, module, &artifacts);
        }
        Ok(graph)
    }

    pub fn root(&self, module: usize) -> Option<MavenNodeId> {
        Some(MavenNodeId(self.modules.get(module)?.range.start))
    }

    pub fn node(&self, id: MavenNodeId) -> Option<&MavenNode> {
        self.nodes.get(id.0)
    }

    pub fn is_complete(&self, module: usize) -> bool {
        self.modules.get(module).is_some_and(|tree| tree.complete)
    }

    /// Includes all versions and reactor modules, preserving type and classifier.
    pub fn occurrences(&self, id: MavenNodeId) -> &[MavenNodeId] {
        self.node(id)
            .and_then(|node| self.occurrences.get(node.artifact))
            .map_or(&[], Vec::as_slice)
    }

    pub fn path(&self, id: MavenNodeId) -> Vec<MavenNodeId> {
        let mut path = Vec::new();
        let mut cursor = Some(id);
        while let Some(id) = cursor
            && let Some(node) = self.node(id)
        {
            path.push(id);
            cursor = node.parent;
        }
        path.reverse();
        path
    }

    /// Depth-first report order. A module query visits just that module's range.
    pub fn iter(&self, module: Option<usize>) -> impl Iterator<Item = (MavenNodeId, &MavenNode)> {
        let range = match module {
            None => 0..self.nodes.len(),
            Some(index) => self
                .modules
                .get(index)
                .map_or(0..0, |tree| tree.range.clone()),
        };
        let start = range.start;
        self.nodes
            .get(range)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(move |(offset, node)| (MavenNodeId(start + offset), node))
    }
}

fn indentation(mut line: &str) -> Result<(usize, &str)> {
    let mut depth = 0;
    while let Some(rest) = line
        .strip_prefix("|  ")
        .or_else(|| line.strip_prefix("   "))
    {
        depth += 1;
        ensure!(depth < MAX_DEPTH, "Maven verbose tree is too deep");
        line = rest;
    }
    if let Some(text) = line
        .strip_prefix("+- ")
        .or_else(|| line.strip_prefix("\\- "))
    {
        Ok((depth + 1, text))
    } else {
        ensure!(depth == 0, "Invalid Maven tree indentation");
        Ok((0, line))
    }
}

impl MavenNode {
    fn parse_dependency(&mut self, text: &str) -> Result<bool> {
        let (coordinate, details) = if let Some(omitted) = text.strip_prefix('(') {
            self.resolution = MavenResolution::Omitted;
            let omitted = omitted
                .strip_suffix(')')
                .context("Invalid Maven omission")?;
            omitted.split_once(" - ").unwrap_or((omitted, ""))
        } else if let Some((coordinate, details)) = text.split_once(" (") {
            (
                coordinate,
                details
                    .strip_suffix(')')
                    .context("Invalid Maven annotation")?,
            )
        } else {
            (text, "")
        };
        let (coordinate, scope) = coordinate.rsplit_once(':').context("Missing Maven scope")?;
        self.scope = identifier(scope)?.to_owned();
        let (coordinate, revision) = coordinate
            .rsplit_once(':')
            .context("Missing Maven version")?;
        let mut parts = coordinate.split(':');
        self.coordinate = dependency_coordinate(
            parts.next().context("Missing Maven group")?,
            parts.next().context("Missing Maven artifact")?,
            revision,
            Some(parts.next().context("Missing Maven type")?),
            parts.next(),
        )?;
        ensure!(parts.next().is_none(), "Invalid Maven artifact");

        // Do not retain arbitrary annotations. They can include paths or interpolated values.
        let mut complete = true;
        for detail in details.split("; ").filter(|detail| !detail.is_empty()) {
            if let Some(value) = detail.strip_prefix("version managed from ") {
                self.version_managed_from = Some(version(value)?.to_owned());
            } else if let Some(value) = detail.strip_prefix("scope managed from ") {
                self.scope_managed_from = Some(identifier(value)?.to_owned());
            } else if let Some(value) = detail.strip_prefix("scope updated from ") {
                self.scope_updated_from = Some(identifier(value)?.to_owned());
            } else if let Some(value) = detail.strip_prefix("scope not updated to ") {
                self.scope_not_updated_to = Some(identifier(value)?.to_owned());
            } else if detail == "optional" {
                self.optional = Some(true);
            } else if self.resolution == MavenResolution::Omitted {
                self.resolution = match detail {
                    "omitted for duplicate" => MavenResolution::Duplicate,
                    "omitted for cycle" => MavenResolution::Cycle,
                    _ => {
                        let Some(value) = detail.strip_prefix("omitted for conflict with ") else {
                            complete = false;
                            continue;
                        };
                        MavenResolution::Conflict(version(value)?.to_owned())
                    }
                };
            } else {
                complete = false;
            }
        }
        Ok(complete && self.resolution != MavenResolution::Omitted)
    }
}

// An ambiguous report or declaration must never be resolved by insertion order.
fn insert_unique<K: Eq + Hash, V>(map: &mut HashMap<K, Option<V>>, key: K, value: V) -> bool {
    map.entry(key)
        .and_modify(|entry| *entry = None)
        .or_insert(Some(value))
        .is_some()
}

fn declarations(
    dependencies: &[MavenDependency],
    artifacts: &HashMap<String, usize>,
) -> HashMap<usize, Option<usize>> {
    let mut indices = HashMap::new();
    for (index, dependency) in dependencies.iter().enumerate() {
        if let Some(artifact) = key(&dependency.coordinate)
            && let Some(&id) = artifacts.get(&artifact)
        {
            insert_unique(&mut indices, id, index);
        }
    }
    indices
}

fn reconcile(
    nodes: &mut [MavenNode],
    start: usize,
    module: &MavenModule,
    artifacts: &HashMap<String, usize>,
) -> bool {
    let direct = declarations(&module.dependencies, artifacts);
    let managed = declarations(&module.managed, artifacts);
    let mut complete = true;
    let mut pending = HashMap::<(MavenNodeId, &str), Option<&MavenDependency>>::new();
    let mut selected = HashMap::new();
    for (offset, node) in nodes.iter_mut().enumerate() {
        let id = MavenNodeId(start + offset);
        let children = if let Some(parent) = node.parent {
            if node.depth == 1 {
                node.declaration = direct.get(&node.artifact).copied().flatten();
            }
            node.managed = managed.get(&node.artifact).copied().flatten();
            if node.resolution != MavenResolution::Unknown {
                continue;
            }
            // Only a matching edge from a confirmed parent can introduce more selected edges.
            let Some(Some(dependency)) = pending.remove(&(parent, node.coordinate.as_str())) else {
                complete = false;
                continue;
            };
            if node.scope != dependency.scope {
                complete = false;
                continue;
            }
            complete &= node
                .optional
                .is_none_or(|value| value == dependency.optional);
            node.optional = Some(dependency.optional);
            node.resolution = MavenResolution::Selected;
            if let Some((_, revision)) = dependency.coordinate.rsplit_once(':') {
                complete &= insert_unique(&mut selected, node.artifact, (id, revision));
            }
            &dependency.children
        } else {
            &module.tree
        };
        for child in children {
            complete &= insert_unique(&mut pending, (id, child.coordinate.as_str()), child);
        }
    }

    complete &= pending.is_empty();
    // A deeper omitted occurrence may precede the winner in Maven's traversal.
    for node in nodes {
        let expected = match &node.resolution {
            MavenResolution::Conflict(revision) => revision.as_str(),
            MavenResolution::Duplicate => node.coordinate.rsplit(':').next().unwrap_or_default(),
            _ => continue,
        };
        if let Some(Some((id, revision))) = selected.get(&node.artifact)
            && *revision == expected
        {
            node.winner = Some(*id);
        } else {
            complete = false;
        }
    }
    complete
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maven::model::parse_reports;
    use anyhow::bail;
    use std::fmt::Write as _;

    const REPORT: &str = r"g:library:jar:1
\- g:shared:jar:9:runtime
g:app:jar:1
+- g:left:jar:1:compile
|  +- (g:shared:jar:1:test - version managed from 0.9; scope managed from provided; omitted for conflict with 2)
|  +- (g:shared:jar:2:compile - omitted for duplicate)
|  +- g:shared:jar:tests:2:runtime
|  +- g:shared:zip:2:compile
|  \- (g:left:jar:1:compile - omitted for cycle)
\- g:shared:jar:2:compile (scope updated from runtime; scope not updated to test)";

    fn modules() -> Result<Vec<MavenModule>> {
        let effective = r#"<projects>
            <project>
                <groupId>g</groupId><artifactId>app</artifactId><version>1</version>
                <dependencyManagement><dependencies><dependency>
                    <groupId>g</groupId><artifactId>shared</artifactId>
                    <version>2</version> <!-- g:bom:1, line 5 -->
                </dependency></dependencies></dependencyManagement>
                <dependencies><dependency>
                    <groupId>g</groupId><artifactId>shared</artifactId><version>2</version>
                    <optional>true</optional>
                </dependency></dependencies>
            </project>
            <project><groupId>g</groupId><artifactId>library</artifactId><version>1</version></project>
        </projects>"#;
        let selected = r#"{"groupId":"g","artifactId":"app","version":"1","children":[
            {"groupId":"g","artifactId":"left","version":"1","children":[
                {"groupId":"g","artifactId":"shared","version":"2","classifier":"tests","scope":"runtime"},
                {"groupId":"g","artifactId":"shared","version":"2","type":"zip"}]},
            {"groupId":"g","artifactId":"shared","version":"2","optional":"true"}]}
            {"groupId":"g","artifactId":"library","version":"1","children":[
                {"groupId":"g","artifactId":"shared","version":"9","scope":"runtime"}]}"#;
        Ok(parse_reports(effective, selected, "")?.modules)
    }

    #[test]
    fn traces_omissions_to_the_selected_path_in_the_same_module() -> Result<()> {
        let modules = modules()?;
        let graph = MavenDependencyGraph::parse(&modules, &REPORT.replace('\n', "\r\n"))?;
        assert!(graph.is_complete(0) && graph.is_complete(1));
        let app = graph.root(0).context("app")?;
        let library = graph.root(1).context("library")?;
        assert!(library.index() < app.index());
        let node = |id| graph.node(id).context("missing graph node");
        let &[left, winner] = node(app)?.children.as_slice() else {
            bail!("Expected two direct dependencies")
        };
        let &[conflict, duplicate, classified, archive, cycle] = node(left)?.children.as_slice()
        else {
            bail!("Missing transitive occurrences")
        };
        let other = *node(library)?.children.first().context("other module")?;
        assert_eq!(graph.path(conflict), [app, left, conflict]);
        assert_eq!(graph.path(winner), [app, winner]);
        assert_eq!(
            graph.occurrences(winner),
            [other, conflict, duplicate, winner]
        );
        assert_eq!(graph.occurrences(classified), [classified]);
        assert_eq!(graph.occurrences(archive), [archive]);
        assert_eq!(node(classified)?.coordinate, "g:shared:jar:tests:2");
        assert_eq!(node(classified)?.managed, None);
        assert_eq!(node(archive)?.managed, None);
        assert_eq!(node(cycle)?.resolution, MavenResolution::Cycle);
        assert!(node(cycle)?.children.is_empty());
        assert_eq!(node(cycle)?.winner, None);
        assert_eq!(node(duplicate)?.resolution, MavenResolution::Duplicate);
        assert_eq!(node(duplicate)?.winner, Some(winner));
        assert_eq!(node(duplicate)?.declaration, None);
        assert_eq!(
            node(conflict)?.resolution,
            MavenResolution::Conflict("2".into())
        );
        assert_eq!(node(conflict)?.winner, Some(winner));
        assert_eq!(node(conflict)?.version_managed_from.as_deref(), Some("0.9"));
        assert_eq!(
            node(conflict)?.scope_managed_from.as_deref(),
            Some("provided")
        );
        assert_eq!(node(conflict)?.optional, None);
        assert_eq!(node(conflict)?.managed, Some(0));
        assert_eq!(node(winner)?.resolution, MavenResolution::Selected);
        assert_eq!(node(winner)?.scope_updated_from.as_deref(), Some("runtime"));
        assert_eq!(node(winner)?.scope_not_updated_to.as_deref(), Some("test"));
        assert_eq!(node(winner)?.optional, Some(true));
        assert_eq!(node(winner)?.declaration, Some(0));
        assert_eq!(node(winner)?.managed, Some(0));
        assert_eq!(node(other)?.optional, Some(false));
        assert_eq!(node(other)?.managed, None);
        Ok(())
    }

    #[test]
    fn never_infers_winners_from_another_module_or_from_an_ambiguous_edge() -> Result<()> {
        let mut modules = modules()?;
        let mismatch = REPORT.replace("conflict with 2", "conflict with 9");
        let graph = MavenDependencyGraph::parse(&modules, &mismatch)?;
        assert!(!graph.is_complete(0) && graph.is_complete(1));
        let (_, conflict) = graph
            .iter(Some(0))
            .find(|(_, node)| matches!(node.resolution, MavenResolution::Conflict(_)))
            .context("conflict")?;
        assert!(conflict.winner.is_none());

        let app = modules.first_mut().context("app")?;
        app.tree.push(app.tree.last().context("shared")?.clone());
        let graph = MavenDependencyGraph::parse(&modules, REPORT)?;
        assert!(!graph.is_complete(0));
        assert!(graph.iter(Some(0)).all(|(_, node)| node.winner.is_none()));
        Ok(())
    }

    #[test]
    fn requires_selected_parent_chain_scope_type_and_classifier() -> Result<()> {
        let modules = modules()?;
        for report in [
            REPORT.replace("left:jar:1:compile", "left:jar:1:runtime"),
            REPORT.replace("jar:tests:2", "jar:sources:2"),
            REPORT.replace("shared:zip:2", "shared:war:2"),
            REPORT.replace("shared:jar:tests:2", "shared:jar:tests:3"),
            REPORT.replace("|  +- g:shared:zip", "+- g:shared:zip"),
        ] {
            let graph = MavenDependencyGraph::parse(&modules, &report)?;
            assert!(!graph.is_complete(0) && graph.is_complete(1));
            assert!(
                graph
                    .iter(Some(0))
                    .any(|(_, node)| node.resolution == MavenResolution::Unknown)
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_reports_without_retaining_untrusted_text() -> Result<()> {
        let modules = modules()?;
        let report = REPORT.replace("omitted for cycle", "private-value /some/path");
        let graph = MavenDependencyGraph::parse(&modules, &report)?;
        assert!(
            graph
                .iter(Some(0))
                .any(|(_, node)| node.resolution == MavenResolution::Omitted)
        );
        assert!(!graph.is_complete(0));
        assert!(!format!("{graph:?}").contains("private-value"));
        for report in [
            REPORT.replace("g:library:jar:1", "g:library:jar:2"),
            REPORT.replace("g:shared:jar:9", "g:shared:jar:/private-value"),
            REPORT.replace("from 0.9", "from https://private-value"),
            REPORT.replace("+- g:left", "|  +- g:left"),
            format!("{REPORT}\ng:app:jar:1"),
            format!("{REPORT}\n{}+- g:deep:jar:1:test", "|  ".repeat(MAX_DEPTH)),
            format!("{REPORT}\n+- {}", "x".repeat(8192)),
            "g:app:jar:1".to_owned(),
        ] {
            let error = MavenDependencyGraph::parse(&modules, &report).expect_err("invalid tree");
            assert!(!error.to_string().contains("private-value"));
        }
        assert!(MavenDependencyGraph::parse(&modules, &" ".repeat(MAX_REPORT_BYTES + 1)).is_err());
        assert_eq!(key("g:a:1"), key("g:a:jar:1"));
        assert_eq!(key("g:a:jar:tests:1").as_deref(), Some("g:a:jar:tests"));
        assert_eq!(key("g:a:jar:tests:1:extra"), None);
        Ok(())
    }

    #[test]
    fn indexes_large_reactors_without_materializing_all_paths() -> Result<()> {
        let template = modules()?.pop().context("library")?;
        let shared = template.tree.first().context("shared")?;
        let mut modules = Vec::new();
        let mut report = String::new();
        for module_index in 0..100 {
            let mut module = template.clone();
            module.artifact_id = format!("library-{module_index}");
            module.tree.clear();
            writeln!(report, "g:{}:jar:1", module.artifact_id)?;
            for index in 0..200 {
                let mut parent = shared.clone();
                parent.coordinate = format!("g:parent-{index}:1");
                let (branch, indent) = if index == 199 {
                    ("\\-", "   ")
                } else {
                    ("+-", "|  ")
                };
                writeln!(report, "{branch} g:parent-{index}:jar:1:runtime")?;
                if index == 0 {
                    parent.children.push(shared.clone());
                    writeln!(report, "{indent}\\- g:shared:jar:9:runtime")?;
                } else {
                    writeln!(
                        report,
                        "{indent}\\- (g:shared:jar:9:runtime - omitted for duplicate)"
                    )?;
                }
                module.tree.push(parent);
            }
            modules.push(module);
        }
        let graph = MavenDependencyGraph::parse(&modules, &report)?;
        assert_eq!(graph.iter(None).count(), 40_100);
        assert!(graph.iter(Some(100)).next().is_none());
        for index in 0..modules.len() {
            assert!(graph.is_complete(index));
            let root = graph.root(index).context("root")?;
            assert_eq!(graph.node(root).context("module")?.children.len(), 200);
            let (omitted, node) = graph.iter(Some(index)).last().context("last occurrence")?;
            let winner = node.winner.context("winner")?;
            assert_eq!(graph.node(winner).context("selected")?.module, index);
            assert_eq!(graph.occurrences(omitted).len(), 20_000);
            assert_eq!(graph.path(omitted).first(), Some(&root));
        }
        Ok(())
    }
}
