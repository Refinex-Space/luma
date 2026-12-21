use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Default, Clone)]
pub struct JavaDependencyGraph {
    dependencies: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    dependents: HashMap<PathBuf, Vec<Arc<Path>>>,
    build_order: Vec<Vec<PathBuf>>,
    cycle_indices: Vec<usize>,
}

impl JavaDependencyGraph {
    pub(super) fn new(edges: BTreeMap<PathBuf, BTreeSet<PathBuf>>) -> Self {
        let mut graph = Self {
            dependencies: edges,
            ..Self::default()
        };
        for (module, dependencies) in &graph.dependencies {
            let module = Arc::<Path>::from(module.as_path());
            for dependency in dependencies {
                graph
                    .dependents
                    .entry(dependency.clone())
                    .or_default()
                    .push(module.clone());
            }
        }
        graph.order_components();
        graph
    }

    /// An empty set denotes a known module with no resolved project dependencies.
    pub fn dependencies(&self, module: &Path) -> Option<&BTreeSet<PathBuf>> {
        self.dependencies.get(module)
    }

    /// Keep changed paths even if a module has already left this snapshot.
    pub fn affected(&self, changed: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
        let mut pending: Vec<_> = changed.iter().map(PathBuf::as_path).collect();
        let mut affected: HashSet<_> = pending.iter().copied().collect();
        while let Some(module) = pending.pop() {
            for dependent in self.dependents.get(module).into_iter().flatten() {
                if affected.insert(dependent.as_ref()) {
                    pending.push(dependent.as_ref());
                }
            }
        }
        affected.into_iter().map(Path::to_path_buf).collect()
    }

    /// Dependencies precede their consumers. Members of a cycle share one group.
    pub fn build_order(&self) -> &[Vec<PathBuf>] {
        &self.build_order
    }

    /// Includes singleton groups only when the module depends on itself.
    pub fn cycles(&self) -> impl Iterator<Item = &[PathBuf]> {
        self.cycle_indices
            .iter()
            .filter_map(|&index| self.build_order.get(index).map(Vec::as_slice))
    }

    fn order_components(&mut self) {
        // Starting Kosaraju's first pass on the reverse edges gives dependency-first
        // components. Explicit DFS frames keep long module chains off the call stack.
        let dependents = |module: &Path| self.dependents.get(module).into_iter().flatten().rev();
        let mut visited = HashSet::with_capacity(self.dependencies.len());
        let mut finished = Vec::with_capacity(self.dependencies.len());
        let mut frames = Vec::new();
        for root in self.dependencies.keys().rev() {
            if !visited.insert(root.as_path()) {
                continue;
            }
            frames.push((root.as_path(), dependents(root)));
            while let Some((module, children)) = frames.last_mut() {
                if let Some(child) = children.next() {
                    if visited.insert(child.as_ref()) {
                        frames.push((child.as_ref(), dependents(child)));
                    }
                } else {
                    finished.push(*module);
                    frames.pop();
                }
            }
        }

        let mut pending = Vec::new();
        for root in finished.into_iter().rev() {
            if !visited.remove(root) {
                continue;
            }
            let mut component = Vec::new();
            let mut self_loop = false;
            pending.push(root);
            while let Some(module) = pending.pop() {
                component.push(module.to_path_buf());
                for dependency in self.dependencies.get(module).into_iter().flatten() {
                    if visited.remove(dependency.as_path()) {
                        pending.push(dependency.as_path());
                    } else if dependency == module {
                        self_loop = true;
                    }
                }
            }
            if component.len() > 1 || self_loop {
                component.sort_unstable();
                self.cycle_indices.push(self.build_order.len());
            }
            self.build_order.push(component);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modules(paths: &[&str]) -> BTreeSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn graph(edges: &[(&str, &[&str])]) -> JavaDependencyGraph {
        JavaDependencyGraph::new(
            edges
                .iter()
                .map(|(module, dependencies)| (PathBuf::from(module), modules(dependencies)))
                .collect(),
        )
    }

    #[test]
    fn shared_dependency_precedes_both_branches() {
        let graph = graph(&[
            ("/app", &["/api", "/storage"]),
            ("/api", &["/common"]),
            ("/storage", &["/common"]),
            ("/common", &[]),
        ]);
        assert_eq!(
            graph.build_order(),
            ["/common", "/api", "/storage", "/app"].map(|module| vec![PathBuf::from(module)])
        );
        assert_eq!(
            graph.dependencies(Path::new("/app")),
            Some(&modules(&["/api", "/storage"]))
        );
        assert_eq!(
            graph.dependencies(Path::new("/common")),
            Some(&modules(&[]))
        );
        assert!(graph.dependencies(Path::new("/unknown")).is_none());
        assert_eq!(graph.cycles().count(), 0);
    }

    #[test]
    fn cycles_exclude_upstream_and_downstream_modules() {
        let graph = graph(&[
            ("/base", &[]),
            ("/alpha", &["/base", "/beta"]),
            ("/beta", &["/alpha"]),
            ("/loop", &["/loop", "/alpha"]),
            ("/client", &["/loop"]),
        ]);
        let pair = vec![PathBuf::from("/alpha"), PathBuf::from("/beta")];
        let singleton = vec![PathBuf::from("/loop")];
        assert_eq!(graph.cycles().collect::<Vec<_>>(), [&pair, &singleton]);
        assert_eq!(
            graph.build_order(),
            [
                vec![PathBuf::from("/base")],
                pair,
                singleton,
                vec![PathBuf::from("/client")]
            ]
        );
        assert_eq!(
            graph.affected(&modules(&["/alpha"])),
            modules(&["/alpha", "/beta", "/loop", "/client"])
        );
    }

    #[test]
    fn changes_only_reach_transitive_dependents() {
        let graph = graph(&[
            ("/app", &["/api", "/storage"]),
            ("/api", &["/shared"]),
            ("/storage", &["/shared"]),
            ("/shared", &[]),
            ("/other", &[]),
        ]);
        assert!(graph.affected(&BTreeSet::new()).is_empty());
        assert_eq!(
            graph.affected(&modules(&["/api", "/removed"])),
            modules(&["/api", "/app", "/removed"])
        );
        assert_eq!(
            graph.affected(&modules(&["/storage", "/shared"])),
            modules(&["/shared", "/storage", "/api", "/app"])
        );
    }

    #[test]
    fn deep_project_chain_is_stack_safe() {
        let module = |index| PathBuf::from(format!("/project/{index:05}"));
        let graph = JavaDependencyGraph::new(
            (0..10_000)
                .map(|index| {
                    let next = (index < 9_999).then(|| module(index + 1));
                    (module(index), next.into_iter().collect())
                })
                .collect(),
        );
        assert_eq!(graph.build_order().len(), 10_000);
        for (index, group) in graph.build_order().iter().rev().enumerate() {
            assert_eq!(group, &[module(index)]);
        }
        assert_eq!(
            graph.affected(&BTreeSet::from([module(9_999)])).len(),
            10_000
        );
        assert_eq!(graph.affected(&BTreeSet::from([module(0)])).len(), 1);
        assert_eq!(graph.cycles().count(), 0);
    }
}
