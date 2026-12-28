use project::java_project::{JavaUsage, JavaUsageKind, JavaUsageScope, JavaUsages};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    Group(JavaUsageScope),
    Hit(JavaUsageScope, usize),
}

impl Row {
    pub fn project_index(&self) -> Option<usize> {
        match self {
            Self::Group(_) | Self::Hit(JavaUsageScope::Library, _) => None,
            Self::Hit(_, index) => Some(*index),
        }
    }
}

pub(super) struct Group {
    pub scope: JavaUsageScope,
    pub count: usize,
    pub collapsed: bool,
    pub module: Option<String>,
}

struct Selection {
    kind: JavaUsageKind,
    scope: Option<JavaUsageScope>,
    location: lsp::Location,
}

pub(super) struct ResultTree {
    pub items: JavaUsages,
    pub groups: [Group; 4],
    pub rows: Vec<Row>,
    pub cursor: usize,
    pub scope: Option<JavaUsageScope>,
    selections: Vec<Selection>,
}

impl Default for ResultTree {
    fn default() -> Self {
        use JavaUsageScope::*;
        Self {
            items: JavaUsages::default(),
            groups: [Production, Test, Unknown, Library].map(|scope| Group {
                scope,
                count: 0,
                collapsed: false,
                module: None,
            }),
            rows: Vec::new(),
            cursor: 0,
            scope: None,
            selections: Vec::new(),
        }
    }
}

impl ResultTree {
    pub fn clear_selections(&mut self) {
        self.selections.clear();
    }

    pub fn group(&self, scope: JavaUsageScope) -> Option<&Group> {
        self.groups.iter().find(|group| group.scope == scope)
    }

    pub fn count(&self, scope: Option<JavaUsageScope>) -> usize {
        match scope {
            None => self.items.project.len(),
            Some(scope) => self.group(scope).map_or(0, |group| group.count),
        }
    }

    pub fn next_scope(&self, forward: bool) -> Option<JavaUsageScope> {
        // Preserve Right from Project to Libraries and Left back to Project.
        let mut scopes =
            std::iter::once(None).chain(self.groups.iter().rev().map(|group| Some(group.scope)));
        let index = scopes.clone().position(|scope| scope == self.scope)?;
        let count = self.groups.len() + 1;
        let next = if forward {
            index + 1
        } else {
            index + count - 1
        };
        scopes.nth(next % count).flatten()
    }

    pub fn hit(&self, index: usize) -> Option<&JavaUsage> {
        match *self.rows.get(index)? {
            Row::Group(_) => None,
            Row::Hit(JavaUsageScope::Library, index) => self.items.libraries.get(index),
            Row::Hit(_, index) => self.items.project.get(index),
        }
    }

    pub fn current(&self) -> Option<&JavaUsage> {
        self.hit(self.cursor)
    }

    pub fn set_items(&mut self, items: JavaUsages, kind: JavaUsageKind) {
        self.items = items;
        for group in &mut self.groups {
            if group.scope == JavaUsageScope::Library {
                group.count = self.items.libraries.len();
                continue;
            }
            group.count = 0;
            group.module = None;
            for item in self
                .items
                .project
                .iter()
                .filter(|item| item.scope == group.scope)
            {
                if group.count == 0 {
                    group.module.clone_from(&item.module);
                } else if group.module != item.module {
                    group.module = None;
                }
                group.count += 1;
            }
        }
        self.rebuild(kind);
        self.select(self.cursor, kind);
    }

    pub fn select(&mut self, cursor: usize, kind: JavaUsageKind) {
        self.cursor = cursor.min(self.rows.len().saturating_sub(1));
        let Some(usage) = self.current() else {
            return;
        };
        // Numeric indices drift after an import, and multiple calls can occupy the same line.
        let location = lsp::Location::new(usage.uri().clone(), usage.range);
        self.selections
            .retain(|selection| selection.scope != self.scope || selection.kind != kind);
        self.selections.push(Selection {
            kind,
            scope: self.scope,
            location,
        });
    }

    pub fn toggle(&mut self, scope: JavaUsageScope, kind: JavaUsageKind) {
        if let Some(group) = self.groups.iter_mut().find(|group| group.scope == scope) {
            group.collapsed = !group.collapsed;
            self.rebuild(kind);
            if let Some(index) = self.rows.iter().position(|row| *row == Row::Group(scope)) {
                self.cursor = index;
            }
        }
    }

    pub fn rebuild(&mut self, kind: JavaUsageKind) {
        self.rows.clear();
        for group in &self.groups {
            if group.count == 0 || self.scope.is_some_and(|scope| scope != group.scope) {
                continue;
            }
            if self.scope.is_none() {
                if group.scope == JavaUsageScope::Library {
                    continue;
                }
                self.rows.push(Row::Group(group.scope));
                if group.collapsed {
                    continue;
                }
            }
            let items = if group.scope == JavaUsageScope::Library {
                &self.items.libraries
            } else {
                &self.items.project
            };
            self.rows
                .extend(items.iter().enumerate().filter_map(|(index, usage)| {
                    (usage.scope == group.scope).then_some(Row::Hit(usage.scope, index))
                }));
        }
        let saved = self
            .selections
            .iter()
            .find(|selection| selection.kind == kind && selection.scope == self.scope);
        self.cursor = saved
            .and_then(|selection| {
                (0..self.rows.len()).find(|&index| {
                    self.hit(index).is_some_and(|usage| {
                        *usage.uri() == selection.location.uri
                            && usage.range == selection.location.range
                    })
                })
            })
            .or_else(|| self.rows.iter().position(|row| matches!(row, Row::Hit(..))))
            .unwrap_or(0);
    }
}
