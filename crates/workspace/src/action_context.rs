use std::rc::Rc;

use gpui::{Action, App, EntityId, FocusHandle, KeyContext, WeakEntity, Window};

use crate::Workspace;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionAvailability {
    Available,
    Disabled(&'static str),
    Stale,
}

impl ActionAvailability {
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Available => None,
            Self::Disabled(reason) => Some(reason),
            Self::Stale => Some(ui::t("This action is no longer available")),
        }
    }
}

pub type ItemActionCheck = Rc<dyn Fn(&dyn Action, &App) -> ActionAvailability>;

/// A picker owns focus while open, but its commands still belong to the
/// original dispatch tree and the document that was visible at invocation.
#[derive(Clone)]
pub struct ActionContext {
    pub focus: FocusHandle,
    pub key_contexts: Vec<KeyContext>,
    workspace: WeakEntity<Workspace>,
    owner: Option<EntityId>,
    check: Option<ItemActionCheck>,
}

impl Workspace {
    pub fn capture_action_context(
        &self,
        focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> ActionContext {
        let owner = self.focus_owner(focus, window, cx);
        let check = owner.and_then(|owner| {
            let pane = self.pane_for_item_id(owner)?;
            let item = pane.read(cx).active_item()?;
            if item.item_id() != owner {
                return None;
            }
            item.item_action_check(cx)
        });
        ActionContext {
            focus: focus.clone(),
            key_contexts: window.context_stack(),
            workspace: self.weak_handle(),
            owner,
            check,
        }
    }
}

impl ActionContext {
    fn presentation(&self, action: &dyn Action, window: &Window, cx: &App) -> ActionAvailability {
        let (Some(workspace), Some(owner)) = (self.workspace.upgrade(), self.owner) else {
            return ActionAvailability::Stale;
        };
        let workspace = workspace.read(cx);
        if !workspace.owns_window_chrome()
            || workspace.focus_owner(&self.focus, window, cx) != Some(owner)
        {
            return ActionAvailability::Stale;
        }
        self.check
            .as_ref()
            .map_or(ActionAvailability::Available, |check| check(action, cx))
    }

    /// Virtualized rows are built during prepaint. GPUI may already have moved
    /// the source view's listeners into the next dispatch tree at that point.
    /// Only use this for rows collected from the original command catalog.
    pub fn presentation_reason(
        &self,
        action: &dyn Action,
        window: &Window,
        cx: &App,
    ) -> Option<&'static str> {
        self.presentation(action, window, cx).reason()
    }

    fn availability(&self, action: &dyn Action, window: &Window, cx: &App) -> ActionAvailability {
        if !window.is_action_available_in(action, &self.focus, cx) {
            return ActionAvailability::Stale;
        }
        self.presentation(action, window, cx)
    }

    /// Disabled actions may still be rebound while this is the same command target.
    pub fn is_current(&self, action: &dyn Action, window: &Window, cx: &App) -> bool {
        self.availability(action, window, cx) != ActionAvailability::Stale
    }

    pub fn unavailable_reason(
        &self,
        action: &dyn Action,
        window: &Window,
        cx: &App,
    ) -> Option<&'static str> {
        self.availability(action, window, cx).reason()
    }
}
