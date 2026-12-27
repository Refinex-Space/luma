use super::*;

/// A preview may only narrow the scanned actions. It cannot permit replacements or
/// reactivate a blocked row, even if an old UI callback outlives a rescan.
#[derive(Debug)]
pub struct Selection {
    plan: Uuid,
    included: Vec<bool>,
}

impl Selection {
    pub fn new(plan: &Plan) -> Self {
        Self {
            plan: plan.id,
            included: plan.items.iter().map(|item| item.skip.is_none()).collect(),
        }
    }

    pub fn includes(&self, index: usize) -> bool {
        self.included.get(index).copied().unwrap_or(false)
    }

    pub fn clear(&mut self) {
        self.included.fill(false);
    }

    fn check(&self, plan: &Plan) -> Result<()> {
        ensure!(
            self.plan == plan.id && self.included.len() == plan.items.len(),
            CHANGED
        );
        Ok(())
    }

    pub fn set(&mut self, plan: &Plan, index: usize, selected: bool) -> Result<()> {
        self.check(plan)?;
        let item = plan.items.get(index).context(CHANGED)?;
        ensure!(item.skip.is_none(), UNSAFE);
        *self.included.get_mut(index).context(CHANGED)? = selected;
        if selected {
            let mut current = index;
            while let Some(parent) = plan.items.get(current).and_then(|item| item.parent) {
                ensure!(
                    parent < current
                        && plan
                            .items
                            .get(parent)
                            .is_some_and(|item| item.skip.is_none()),
                    UNSAFE
                );
                *self.included.get_mut(parent).context(CHANGED)? = true;
                current = parent;
            }
        }
        if item.source.kind == Kind::Directory {
            for (child, checked) in plan.items.iter().zip(&mut self.included).skip(index + 1) {
                if child.skip.is_none() && child.target.starts_with(&item.target) {
                    *checked = selected;
                }
            }
        }
        Ok(())
    }

    pub fn differences(&mut self, plan: &Plan) -> Result<()> {
        self.check(plan)?;
        ensure!(
            plan.options.compare && plan.options.conflict != Conflict::KeepBoth,
            CHANGED
        );
        self.retain(plan, |item| {
            item.existing.is_none() || item.same == Some(false)
        })
    }

    pub fn retain(&mut self, plan: &Plan, selected: impl Fn(&Item) -> bool) -> Result<()> {
        self.check(plan)?;
        self.clear();
        // The scan orders parents before children. Walk backward once so a changed
        // child also includes every existing directory needed to reach it.
        for (index, item) in plan.items.iter().enumerate().rev() {
            if item.skip.is_none() && (selected(item) || self.includes(index)) {
                *self.included.get_mut(index).context(CHANGED)? = true;
                if let Some(parent) = item.parent {
                    ensure!(parent < index, UNSAFE);
                    *self.included.get_mut(parent).context(CHANGED)? = true;
                }
            }
        }
        Ok(())
    }
}

impl Batch {
    /// Seal the user's exclusions in the journal header before the first write.
    pub fn restrict(&mut self, selection: &Selection) -> Result<()> {
        selection.check(&self.plan)?;
        ensure!(
            !self.restored && self.journal.is_none() && self.results.len() == self.plan.items.len(),
            CHANGED
        );
        for (index, (item, row)) in self.plan.items.iter().zip(&self.results).enumerate() {
            ensure!(
                row.outcome == item.skip.map_or(Outcome::Pending, Outcome::Skipped)
                    && row.temp.is_none(),
                CHANGED
            );
            if selection.includes(index) {
                ensure!(
                    item.skip.is_none()
                        && item.parent.is_none_or(|parent| selection.includes(parent)),
                    UNSAFE
                );
            }
        }
        let plan = Arc::make_mut(&mut self.plan);
        for (index, (item, row)) in plan.items.iter_mut().zip(&mut self.results).enumerate() {
            if item.skip.is_none() && !selection.includes(index) {
                item.skip = Some(Skip::Excluded);
                row.outcome = Outcome::Skipped(Skip::Excluded);
                if item.source.kind == Kind::File {
                    plan.bytes = plan.bytes.checked_sub(item.source.size).context(CHANGED)?;
                }
            }
        }
        Ok(())
    }
}
